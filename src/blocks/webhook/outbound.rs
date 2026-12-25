//! Signed messages to the receiver of an outgoing hook (docs/spec/30 C.12).

use super::{
    Hub,
    store::{self, Hook, Outbound, Signing},
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Outgoing,
    core::{audit, conversations, delivery},
    http::guard,
    net,
    types::*,
    util,
};
use reqwest::{Client, StatusCode, redirect};
use serde_json::{Map, Value, json};
use std::{net::SocketAddr, time::Duration};
use url::{Host, Url};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Pauses before the second and later attempts.
const PAUSES: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2)];
const MAX_PAUSE: f64 = 60.0;
/// Tests have no certificates: their receivers on this machine are reached without TLS.
const LOCAL: bool = cfg!(test);

fn refused() -> Error {
    Error::invalid("Choose an approved webhook receiver.")
}

/// Rules that need no lookup: the address itself, its port, and that it is not this server.
pub fn check_receiver(app: &SharedApp, url: &str, allow_private: bool) -> Result<Url> {
    let local = LOCAL && allow_private && url.starts_with("http://127.0.0.1:");
    let url = if local { Url::parse(url).map_err(|_| refused())? } else { delivery::check_url(url, allow_private)? };
    let own = guard::base_urls(app).iter().filter_map(|u| Url::parse(u).ok()).any(|u| place(&u) == place(&url));
    if own || (!allow_private && url.port_or_known_default() != Some(443)) {
        return Err(refused());
    }
    Ok(url)
}

fn place(url: &Url) -> (String, Option<u16>) {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_lowercase();
    (host, url.port_or_known_default())
}

/// The first address, if a hook may connect to the name at all: one private address among them spoils it.
fn choose(found: &[SocketAddr], allow_private: bool) -> Option<SocketAddr> {
    let fits = allow_private || found.iter().all(|a| net::is_public(a.ip()));
    found.first().copied().filter(|_| fits)
}

/// Looks the receiver up once and gives a client that connects only there.
async fn connect(app: &SharedApp, hook: &Hook, allow_private: bool) -> Option<(Url, Client)> {
    let url = check_receiver(app, &hook.open_url(app)?, allow_private).ok()?;
    let mut client = Client::builder()
        .user_agent("crabwire-Webhook")
        .redirect(redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .no_proxy();
    if let Some(Host::Domain(name)) = url.host() {
        let lookup = tokio::net::lookup_host((name, url.port_or_known_default()?));
        let found: Vec<_> = tokio::time::timeout(TIMEOUT, lookup).await.ok()?.ok()?.collect();
        client = client.resolve(name, choose(&found, allow_private)?);
    }
    Some((url, client.build().ok()?))
}

/// Sends a message of `who` as event `crabwire.message`.
pub async fn message(app: &SharedApp, hub: &Hub, hook: Hook, who: &Caller, out: Outgoing) -> Result<Value> {
    let cap = app.block(&hub.block)?.cfg().raw["daily_cap"].as_u64();
    if let Some(cap) = cap
        && audit::count_today(app, &hub.block, &["send"])? >= cap
    {
        return Err(Error::rate_limited(format!("Today's limit of {cap} webhook messages is reached.")));
    }
    let from = conversations::get(app, &out.handle)?.map_or_else(|| Provenance::of(who).from, |c| c.from);
    let shown = ["agent", "label", "origin", "trust", "requester", "chain"];
    let author: Map<String, Value> = shown.into_iter().map(|k| (k.to_string(), from[k].clone())).collect();
    let data = json!({
        "subject": out.title, "text": out.text, "from": author, "trust": from["trust"], "project": out.project,
        "requester": from["requester"], "chain": from["chain"], "conversation": out.handle,
    });
    let trust = Trust::parse(from["trust"].as_str().unwrap_or_default());
    event(app, hub, &hook, who, trust, "crabwire.message", data).await
}

/// Sends one event and counts how it ended.
pub async fn event(
    app: &SharedApp,
    hub: &Hub,
    hook: &Hook,
    who: &Caller,
    trust: Trust,
    kind: &str,
    data: Value,
) -> Result<Value> {
    let id = format!("msg_{}", hex::encode(util::random_bytes::<12>()));
    let body = json!({"id": id, "type": kind, "data": data, "timestamp": util::iso(util::now())}).to_string();
    let sent = async {
        let settings = hook.outbound().ok_or_else(refused)?;
        let signing = signing(app, hook, settings)?;
        let (url, client) = connect(app, hook, settings.allow_private).await.ok_or_else(refused)?;
        delivery::log(app, &id, "webhook", Some(&who.agent), trust, body.as_bytes())?;
        Delivery { app, hub, url, client, signing, id: &id, body: body.as_bytes() }.run().await
    };
    let status = match sent.await {
        Ok(status) => status,
        Err(e) => {
            store::count_refusal(app, &hook.id, if e.status == 500 { "delivery failed" } else { &e.message })?;
            return Err(e);
        }
    };
    let ok = status.is_some_and(|s| s.is_success());
    match status {
        Some(_) if ok => store::count_event(app, &hook.id)?,
        Some(s) => store::count_refusal(app, &hook.id, &format!("receiver status {}", s.as_u16()))?,
        None => store::count_refusal(app, &hook.id, "receiver unreachable")?,
    }
    let status = status.map(|s| s.as_u16());
    Ok(json!({"ok": ok, "delivered": ok, "status": status, "webhook": hook.name, "id": id}))
}

fn signing(app: &SharedApp, hook: &Hook, settings: &Outbound) -> Result<delivery::Signing> {
    if settings.signing == Signing::V1a {
        return Ok(delivery::Signing::V1a);
    }
    let secrets = hook.secrets(app);
    if secrets.is_empty() {
        return Err(Error::new(503, "secret_unusable", "The secret of this webhook cannot be read. Rotate it."));
    }
    Ok(if settings.signing == Signing::V1 { delivery::Signing::V1(secrets) } else { delivery::Signing::Dual(secrets) })
}

struct Delivery<'a> {
    app: &'a SharedApp,
    hub: &'a Hub,
    url: Url,
    client: Client,
    signing: delivery::Signing,
    id: &'a str,
    body: &'a [u8],
}

impl Delivery<'_> {
    /// Status of the last attempt; `None` when it got no answer.
    async fn run(&self) -> Result<Option<StatusCode>> {
        let mut pauses = PAUSES.into_iter();
        loop {
            let (status, wanted) = self.attempt().await?;
            let again = status.is_none_or(|s| s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS);
            match pauses.next().filter(|_| again) {
                Some(step) => tokio::time::sleep(pause(step, wanted)).await,
                None => return Ok(status),
            }
        }
    }

    /// One attempt with its own timestamp and signature: the status, and the seconds a 429 asks to wait.
    async fn attempt(&self) -> Result<(Option<StatusCode>, Option<f64>)> {
        let _slot = self.hub.connections.acquire().await.map_err(|_| Error::internal("webhook connections closed"))?;
        let mut headers = delivery::sign(self.app, &self.signing, self.id, util::now() as i64, self.body)?;
        headers.push(("content-type".into(), "application/json".into()));
        let answer = delivery::post(&self.client, self.url.clone(), headers, self.body.to_vec(), TIMEOUT).await;
        Ok(answer.map_or((None, None), |r| {
            let limited = r.status() == StatusCode::TOO_MANY_REQUESTS;
            (Some(r.status()), delivery::retry_after(r.headers()).filter(|_| limited))
        }))
    }
}

fn pause(step: Duration, wanted: Option<f64>) -> Duration {
    step.max(Duration::from_secs_f64(wanted.unwrap_or_default().clamp(0.0, MAX_PAUSE)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn receivers_must_be_public_and_someone_else() {
        let app = App::for_tests(test_config(json!({"public_url": "https://crabwire.example.com"})));
        let ok = |url: &str, private| check_receiver(&app, url, private).is_ok();
        assert!(ok("https://hooks.example.com/x", false) && ok("https://hooks.example.com:443/x", false));
        assert!(!ok("https://hooks.example.com:8443/x", false) && ok("https://hooks.example.com:8443/x", true));
        for own in ["https://crabwire.example.com/hooks/x", "https://CRABWIRE.example.com.:443/"] {
            assert!(!ok(own, false) && !ok(own, true), "{own}");
        }
        for private in ["https://169.254.169.254/", "https://[::ffff:127.0.0.1]/", "https://100.64.0.1/"] {
            assert!(!ok(private, false) && ok(private, true), "{private}");
        }
        assert!(!ok("http://127.0.0.1:1/", false) && !ok("http://hooks.example.com/", true));
    }

    #[test]
    fn one_private_address_spoils_a_name() {
        let addr = |a: &str| a.parse::<SocketAddr>().unwrap();
        let (public, private) = (addr("93.184.216.34:443"), addr("[::ffff:127.0.0.1]:443"));
        assert_eq!(choose(&[public], false), Some(public));
        assert_eq!(choose(&[public, private], false), None);
        assert_eq!(choose(&[private, public], true), Some(private));
        assert_eq!(choose(&[], true), None);
    }

    #[test]
    fn pauses_follow_the_receiver_within_a_limit() {
        let half = PAUSES[0];
        assert_eq!(pause(half, None), half);
        assert_eq!(pause(half, Some(0.0)), half);
        assert_eq!(pause(half, Some(3.0)), Duration::from_secs(3));
        assert_eq!(pause(half, Some(120.0)), Duration::from_secs(60));
    }
}
