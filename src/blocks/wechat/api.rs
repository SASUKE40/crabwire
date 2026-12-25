//! The iLink bot API: which hosts may be called, headers, answers and errors.

use crate::{Error, Result, config, config::BlockCfg, util};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

const HOME: &str = "https://ilinkai.weixin.qq.com";
const DOMAIN: &str = "weixin.qq.com";
const CHANNEL_VERSION: &str = "2.4.10";
const SESSION_ENDED: i64 = -14;

pub const SHORT: Duration = Duration::from_secs(10);
pub const NORMAL: Duration = Duration::from_secs(15);
pub const LONG: Duration = Duration::from_secs(35);

/// Why a call failed. Texts from the provider are left out.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// WeChat ended the session; only a new sign-in helps.
    Ended,
    /// No answer in time, which is how a quiet long poll ends.
    Timeout,
    Busy,
    Failed(String),
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Ended => Error::conflict("WeChat ended the session. The owner has to scan a new QR code."),
            Fault::Timeout => Error::upstream("WeChat did not answer in time."),
            Fault::Busy => Error::rate_limited("WeChat asks to slow down. Try again in a minute."),
            Fault::Failed(why) => Error::upstream(format!("WeChat refused the request ({why}).")),
        }
    }
}

/// The hosts this block may talk to: WeChat's, or the one of the `api_url` setting.
pub struct Hosts {
    own: Option<Url>,
}

impl Hosts {
    pub fn new(cfg: &BlockCfg) -> Result<Self> {
        let own = cfg.str("api_url").map(Url::parse).transpose();
        let own = own.map_err(|_| config::error(format!("blocks.{}.api_url must be a URL.", cfg.name)))?;
        Ok(Self { own })
    }

    pub fn home(&self) -> String {
        self.own.as_ref().map_or_else(|| HOME.into(), origin)
    }

    /// Checks a base address that WeChat returned.
    pub fn base(&self, raw: &str) -> Option<String> {
        let url = Url::parse(raw).ok()?;
        let plain = url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/";
        let known = self.own.as_ref().is_some_and(|own| own.origin() == url.origin())
            || url.scheme() == "https" && url.port().is_none() && url.host_str().is_some_and(is_wechat);
        (plain && known).then(|| origin(&url))
    }

    /// Base address of a host that a redirect names.
    pub fn redirect(&self, host: &str) -> Option<String> {
        if host.is_empty() || host.contains(|c: char| "/\\?#@".contains(c) || c.is_whitespace()) {
            return None;
        }
        let scheme = match &self.own {
            Some(own) if own.authority() == host => own.scheme(),
            _ => "https",
        };
        self.base(&format!("{scheme}://{host}"))
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn is_wechat(host: &str) -> bool {
    host == DOMAIN || host.strip_suffix(DOMAIN).is_some_and(|sub| sub.len() > 1 && sub.ends_with('.'))
}

/// Calls to one base address, signed in when there is a token.
#[derive(Clone, Copy)]
pub struct Client<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub token: Option<&'a str>,
}

impl Client<'_> {
    pub async fn get(&self, path: &str, query: &[(&str, &str)], timeout: Duration) -> Result<Value, Fault> {
        let request = self.http.get(self.url(path)).query(query);
        send(request.timeout(timeout)).await
    }

    pub async fn post(&self, path: &str, mut body: Value, timeout: Duration) -> Result<Value, Fault> {
        let uin = u32::from_ne_bytes(util::random_bytes()).to_string();
        let mut request = self
            .http
            .post(self.url(path))
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", util::b64(uin))
            .timeout(timeout);
        if let Some(token) = self.token {
            let agent = concat!("crabwire/", env!("CARGO_PKG_VERSION"));
            body["base_info"] = json!({"channel_version": CHANNEL_VERSION, "bot_agent": agent});
            request = request.bearer_auth(token);
        }
        send(request.json(&body)).await
    }

    fn url(&self, path: &str) -> String {
        format!("{}/ilink/bot/{path}", self.base)
    }
}

async fn send(request: reqwest::RequestBuilder) -> Result<Value, Fault> {
    let request = request.header("iLink-App-Id", "bot").header("iLink-App-ClientVersion", "132106");
    let answer = request.send().await.map_err(network)?;
    match answer.status().as_u16() {
        200..=299 => {}
        401 => return Err(Fault::Ended),
        429 => return Err(Fault::Busy),
        status => return Err(Fault::Failed(format!("HTTP {status}"))),
    }
    let raw = answer.bytes().await.map_err(network)?;
    let body: Value = serde_json::from_slice(&raw).map_err(|_| Fault::Failed("unreadable answer".into()))?;
    let codes = ["ret", "errcode"].map(|key| body[key].as_i64().unwrap_or(0));
    match codes.into_iter().find(|code| *code != 0) {
        None => Ok(body),
        Some(_) if codes.contains(&SESSION_ENDED) => Err(Fault::Ended),
        Some(code) => Err(Fault::Failed(format!("code {code}"))),
    }
}

fn network(e: reqwest::Error) -> Fault {
    if e.is_timeout() && !e.is_connect() { Fault::Timeout } else { Fault::Failed("no connection".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(raw: Value) -> Hosts {
        Hosts::new(&BlockCfg { name: "wechat".into(), kind: "wechat".into(), raw }).unwrap()
    }

    #[test]
    fn only_wechat_hosts_are_called() {
        let hosts = hosts(json!({}));
        assert_eq!(hosts.home(), "https://ilinkai.weixin.qq.com");
        assert_eq!(hosts.base("https://sh.weixin.qq.com/").unwrap(), "https://sh.weixin.qq.com");
        assert_eq!(hosts.redirect("weixin.qq.com").unwrap(), "https://weixin.qq.com");
        for bad in [
            "http://ilinkai.weixin.qq.com",
            "https://weixin.qq.com.evil.example",
            "https://evilweixin.qq.com",
            "https://.weixin.qq.com",
            "https://me@weixin.qq.com",
            "https://weixin.qq.com:8443",
            "https://weixin.qq.com/path",
            "https://127.0.0.1",
            "",
        ] {
            assert_eq!(hosts.base(bad), None, "{bad}");
        }
        for bad in
            ["evil.example", "weixin.qq.com/x", "evil.example/.weixin.qq.com", "a@weixin.qq.com", "weixin.qq.com:1"]
        {
            assert_eq!(hosts.redirect(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_test_server_is_allowed_by_its_exact_address() {
        let hosts = hosts(json!({"api_url": "http://127.0.0.1:9"}));
        assert_eq!(hosts.home(), "http://127.0.0.1:9");
        assert_eq!(hosts.redirect("127.0.0.1:9").unwrap(), "http://127.0.0.1:9");
        assert_eq!(hosts.redirect("127.0.0.1:10"), None);
    }
}
