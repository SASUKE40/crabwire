//! Hands mailbox messages to an agent's HTTP receiver on this computer or its private network.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, action, data, exact_args, fail, manifest, proc::Env, rpc, shared::valid_agent,
        unknown_action,
    },
    util,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, LazyLock},
    time::Duration,
};
use url::{Host, Url};

const RESERVED: &[&str] = &["slack", "local", "mailbox", "agent", "auto", "admin", "config", "core", "memory", "owner"];
const RETRIES: [u64; 2] = [500, 1000];

pub struct Webhook {
    env: Env,
    shared: Arc<Shared>,
}

struct Receiver {
    name: String,
    url: Url,
    bearer: bool,
    key_env: String,
    secret_env: String,
}

impl Webhook {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared }
    }

    /// The valid manifests; bad ones are logged and skipped.
    fn receivers(&self) -> Vec<Receiver> {
        let dir = self.env.config_home().join("crabwire").join("webhook");
        let entries = std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| Some(e.ok()?.path()));
        let mut paths: Vec<_> = entries.filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
        paths.sort();
        let mut out: Vec<Receiver> = vec![];
        for path in paths {
            let parsed = data::read_small(&path, 32 << 10).and_then(|text| Receiver::parse(&data::strict(&text)?));
            match parsed {
                Some(r) if out.len() < 32 && out.iter().all(|o| o.name != r.name) => out.push(r),
                _ => tracing::warn!(file = ?path.file_name().unwrap_or_default(), "skipping an unusable webhook file"),
            }
        }
        out
    }

    async fn wake(&self, args: Value) -> Result<Value> {
        let map = exact_args(&args, &["agent", "conversation", "handle", "message_id", "from", "subject", "text"])?;
        if map.iter().any(|(k, v)| if k == "from" { !v.is_object() } else { !v.is_string() }) {
            return Err(fail("Pass from as an object and everything else as text."));
        }
        let text = |key: &str| map[key].as_str().unwrap_or_default();
        let receiver = self.receivers().into_iter().find(|r| r.name == text("agent"));
        let receiver = receiver.ok_or_else(|| fail("No webhook is set up for this agent on this computer."))?;
        let secret = self.env.get(&receiver.secret_env).ok_or_else(|| fail("The webhook secret is not set."))?;
        let signer = Signer::new(receiver.bearer, secret).ok_or_else(|| fail("The webhook secret is not usable."))?;
        let mut body = map.clone();
        body.insert("type".into(), "crabwire.message".into());
        let hint = format!("To answer, call the crabwire reply tool with conversation=\"{}\".", text("handle"));
        body.insert("reply".into(), hint.into());
        let body = Value::from(body).to_string();
        for delay in RETRIES.into_iter().map(Some).chain([None]) {
            let attempt = receiver.post(&signer, text("message_id"), &body);
            let retry = match tokio::time::timeout(Duration::from_secs(10), attempt).await {
                Ok(Ok(status)) if (200..300).contains(&status) => return Ok(json!({})),
                Ok(Ok(status)) => status == 429 || status >= 500,
                Ok(Err(retry)) => retry,
                Err(_) => true,
            };
            match delay {
                Some(ms) if retry => tokio::time::sleep(Duration::from_millis(ms)).await,
                _ => break,
            }
        }
        Err(fail("The local webhook did not accept the message."))
    }
}

/// How a request proves where it comes from.
enum Signer {
    Bearer(String),
    Standard(Vec<u8>),
}

impl Signer {
    fn new(bearer: bool, secret: &str) -> Option<Self> {
        if bearer {
            let ok = (1..=4096).contains(&secret.len()) && secret.bytes().all(|b| b.is_ascii_graphic());
            return ok.then(|| Self::Bearer(secret.into()));
        }
        let key = util::b64_decode(secret.strip_prefix("whsec_")?)?;
        (24..=64).contains(&key.len()).then_some(Self::Standard(key))
    }

    fn sign(&self, request: reqwest::RequestBuilder, id: &str, body: &str) -> reqwest::RequestBuilder {
        match self {
            Self::Bearer(secret) => request.bearer_auth(secret),
            Self::Standard(key) => {
                let at = util::now() as u64;
                let mac = util::hmac_sha256(key, format!("{id}.{at}.{body}").as_bytes());
                request
                    .header("webhook-id", id)
                    .header("webhook-timestamp", at)
                    .header("webhook-signature", format!("v1,{}", util::b64(mac)))
            }
        }
    }
}

impl Receiver {
    fn parse(manifest: &Value) -> Option<Self> {
        static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\ACRABWIRE_KEY_[A-Z0-9_]{1,52}\z").unwrap());
        static SECRET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\ACRABWIRE_WEBHOOK_[A-Z0-9_]{1,52}\z").unwrap());
        let map = exact_args(manifest, &["name", "url", "auth", "key_env", "secret_env"]).ok()?;
        let text = |key: &str| map[key].as_str();
        let bearer = match text("auth")? {
            "bearer" => true,
            "standard-webhooks" => false,
            _ => return None,
        };
        let name = text("name").filter(|n| valid_agent(n) && !RESERVED.contains(n))?;
        let receiver = Self {
            name: name.into(),
            url: receiver_url(text("url")?)?,
            bearer,
            key_env: text("key_env").filter(|k| KEY.is_match(k))?.into(),
            secret_env: text("secret_env").filter(|k| SECRET.is_match(k))?.into(),
        };
        let literal = match receiver.url.host()? {
            Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
            Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
            Host::Domain(_) => None,
        };
        literal.is_none_or(|ip| receiver.allows(&[ip])).then_some(receiver)
    }

    /// Every address must be private, and a bearer secret crosses plain HTTP only inside this computer.
    fn allows(&self, addresses: &[IpAddr]) -> bool {
        let loopback_only = self.bearer && self.url.scheme() == "http";
        !addresses.is_empty()
            && addresses.iter().all(|ip| {
                let ip = ip.to_canonical();
                if loopback_only { ip.is_loopback() } else { is_private(ip) }
            })
    }

    /// One attempt: the status, or whether a failure is worth another attempt.
    async fn post(&self, signer: &Signer, id: &str, body: &str) -> std::result::Result<u16, bool> {
        let port = self.url.port_or_known_default().ok_or(false)?;
        let mut builder = rpc::local_http();
        let addresses: Vec<SocketAddr> = match self.url.host().ok_or(false)? {
            Host::Ipv4(ip) => vec![(ip, port).into()],
            Host::Ipv6(ip) => vec![(ip, port).into()],
            Host::Domain(name) => {
                let found: Vec<_> = tokio::net::lookup_host((name, port)).await.map_err(|_| true)?.collect();
                builder = builder.resolve_to_addrs(name, &found);
                found
            }
        };
        if !self.allows(&addresses.iter().map(SocketAddr::ip).collect::<Vec<_>>()) {
            return Err(false);
        }
        let client = builder.build().map_err(|_| false)?;
        let request = client.post(self.url.clone()).header("content-type", "application/json").body(body.to_string());
        Ok(signer.sign(request, id, body).send().await.map_err(|_| true)?.status().as_u16())
    }
}

fn receiver_url(raw: &str) -> Option<Url> {
    if raw.len() > 4096 || raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\' || c == '#') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let plain = url.username().is_empty() && url.password().is_none() && url.port() != Some(0);
    (["http", "https"].contains(&url.scheme()) && plain && url.has_host()).then_some(url)
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            (ip.is_loopback() || ip.is_private() || (a == 100 && (64..128).contains(&b)))
                && ip != Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            (ip.is_loopback() || s[0] & 0xfe00 == 0xfc00) && !(s[0] == 0xfd00 && s[1] == 0xec2)
        }
    }
}

#[async_trait::async_trait]
impl Capability for Webhook {
    fn name(&self) -> &'static str {
        "webhook"
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let text = || json!({"type": "string"});
        let wake = action(
            "Deliver a mailbox message to an agent's local webhook.",
            json!({"agent": text(), "conversation": text(), "handle": text(), "message_id": text(),
                "from": {"type": "object"}, "subject": text(), "text": text()}),
        );
        let events = ["webhook.routes".to_string()];
        Some(manifest(
            "1",
            "Local webhook",
            "Wake agents that listen on a local webhook.",
            json!({"wake": wake}),
            &events,
        ))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        let route = |r: &Receiver| match self.env.get(&r.key_env) {
            Some(key) => Some(json!({"agent": r.name, "key": key})),
            None => {
                tracing::warn!(agent = r.name, variable = r.key_env, "webhook skipped: its key is not set");
                None
            }
        };
        let routes: Vec<Value> = self.receivers().iter().filter_map(route).collect();
        for delay in RETRIES.into_iter().map(Some).chain([None]) {
            let payload = json!({"routes": routes});
            if let Ok(reply) = self.shared.emit(&ctx, "webhook", "webhook.routes", payload).await {
                for agent in reply["refused"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    tracing::warn!(agent = util::clip(agent, 40), "the server refused this webhook; check its key");
                }
                return Ok(());
            }
            match delay {
                Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => tracing::warn!("local webhooks could not be registered"),
            }
        }
        Ok(())
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "wake" => self.wake(args).await,
            _ => Err(unknown_action()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use std::sync::{Mutex, atomic::Ordering};

    const SECRET: &str = concat!("whsec_", "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");

    fn write(bed: &Bed, file: &str, text: &str) {
        let dir = bed.path(".config/crabwire/webhook");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
    }
    fn entry(name: &str, url: &str, auth: &str) -> String {
        json!({"name": name, "url": url, "auth": auth, "key_env": "CRABWIRE_KEY_A", "secret_env": "CRABWIRE_WEBHOOK_A"})
            .to_string()
    }
    fn args(agent: &str) -> Value {
        json!({"agent": agent, "conversation": "h_r", "handle": "h_1", "message_id": "m1", "from": {"name": "é"},
            "subject": "s", "text": "t"})
    }

    #[test]
    fn manifests_are_strict() {
        let parse = |t: &str| data::strict(t.as_bytes()).and_then(|v| Receiver::parse(&v)).is_some();
        let standard = |url: &str| parse(&entry("a", url, "standard-webhooks"));
        for ok in
            ["http://10.0.0.1/x", "https://localhost:1/", "http://100.64.0.1/", "http://[fd00::1]/", "http://name/"]
        {
            assert!(standard(ok), "{ok}");
        }
        for bad in [
            "http://1.1.1.1/",
            "http://100.100.100.200/",
            "http://[fd00:ec2::254]/",
            "http://169.254.169.254/",
            "http://u@localhost/",
            "http://localhost/#a",
            "ftp://localhost/",
            "http://[::ffff:1.1.1.1]/",
            "http://a b/",
        ] {
            assert!(!standard(bad), "{bad}");
        }
        assert!(standard("http://[::ffff:10.0.0.1]/"));
        assert!(!parse(&entry("a", "http://10.0.0.1/", "bearer")), "bearer needs loopback over http");
        assert!(parse(&entry("a", "https://10.0.0.1/", "bearer")));
        assert!(!parse(&entry("owner", "http://localhost/", "bearer")));
        assert!(!parse(&entry("a", "http://localhost/", "bearer").replace("\"name\"", "\"name\":\"a\",\"name\"")));
        assert!(!parse(&entry("a", "http://localhost/", "bearer").replace("CRABWIRE_KEY_A", "OTHER")));
    }

    #[test]
    fn one_public_address_spoils_a_name() {
        let r = Receiver::parse(&serde_json::from_str(&entry("a", "https://name/", "bearer")).unwrap()).unwrap();
        let ip = |t: &str| t.parse::<IpAddr>().unwrap();
        assert!(r.allows(&[ip("10.0.0.1"), ip("::1")]));
        assert!(!r.allows(&[ip("10.0.0.1"), ip("1.1.1.1")]));
        assert!(!r.allows(&[]));
    }

    #[tokio::test]
    async fn wakes_are_signed_and_retried_with_the_same_body() {
        type Seen = Arc<Mutex<Vec<(HeaderMap, String)>>>;
        let seen = Seen::default();
        let log = seen.clone();
        let hook = move |headers: HeaderMap, body: String| async move {
            let mut log = log.lock().unwrap();
            log.push((headers, body));
            if log.len() == 1 { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::OK }
        };
        let moved = || async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/hook")]).into_response() };
        let app = Router::new().route("/hook", post(hook)).route("/moved", post(moved));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async { axum::serve(listener, app).await });

        let bed = Bed::new();
        write(&bed, "a.json", &entry("std", &format!("http://localhost:{port}/hook"), "standard-webhooks"));
        write(&bed, "b.json", &entry("moved", &format!("http://127.0.0.1:{port}/moved"), "standard-webhooks"));
        write(&bed, "c.json", "{");
        let cap = Webhook::new(bed.env(&[("CRABWIRE_WEBHOOK_A", SECRET)]), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        assert_eq!(cap.invoke(&ctx, "wake", args("std")).await.unwrap(), json!({}));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1, seen[1].1);
        let (headers, body) = &seen[1];
        assert_eq!(headers["webhook-id"], "m1");
        let at = headers["webhook-timestamp"].to_str().unwrap();
        let key: Vec<u8> = (0..32).collect();
        let mac = util::b64(util::hmac_sha256(&key, format!("m1.{at}.{body}").as_bytes()));
        assert_eq!(headers["webhook-signature"], format!("v1,{mac}"));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!((&body["type"], &body["from"]["name"]), (&json!("crabwire.message"), &json!("é")));
        assert!(body["reply"].as_str().unwrap().contains("h_1"));

        assert!(cap.invoke(&ctx, "wake", args("moved")).await.is_err());
        assert!(cap.invoke(&ctx, "wake", args("nobody")).await.is_err());
        let mut extra = args("std");
        extra["x"] = 1.into();
        assert!(cap.invoke(&ctx, "wake", extra).await.is_err());
    }

    #[test]
    fn secrets() {
        assert!(Signer::new(false, SECRET).is_some());
        assert!(Signer::new(false, "whsec_AAEC").is_none() && Signer::new(false, "AAEC").is_none());
        assert!(Signer::new(true, "abc").is_some());
        assert!(Signer::new(true, "a b").is_none() && Signer::new(true, &"a".repeat(4097)).is_none());
    }

    #[tokio::test]
    async fn routes_are_sent_even_when_empty() {
        let bed = Bed::new();
        let ctx = bed.ctx(Value::Null);
        let cap = Webhook::new(bed.env(&[("CRABWIRE_KEY_A", "crabwire_k")]), bed.shared.clone());
        assert!(cap.manifest(&ctx).await.is_some());
        bed.host.refuse.store(1, Ordering::SeqCst);
        cap.run(ctx.clone()).await.unwrap();
        write(&bed, "a.json", &entry("std", "http://localhost/", "standard-webhooks"));
        cap.run(ctx).await.unwrap();
        assert_eq!(
            bed.host.of("webhook.routes"),
            [json!({"routes": []}), json!({"routes": [{"agent": "std", "key": "crabwire_k"}]})]
        );
    }
}
