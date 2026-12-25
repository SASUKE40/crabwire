//! Where a request comes from (client address behind trusted proxies) and which public URL it was sent to.

use crate::{app::SharedApp, config::Config};
use axum::http::{HeaderMap, Uri, header};
use ipnet::IpNet;
use std::net::{IpAddr, Ipv6Addr};
use url::Url;

// Requests without a usable address share a bucket each, so a broken header never locks out a real client.
// The addresses are from the discard-only range 100::/64, which no peer can have.
pub const NO_PEER: IpAddr = marker(1);
pub const INVALID_FORWARDED: IpAddr = marker(2);
pub const TRUSTED_ONLY: IpAddr = marker(3);

const fn marker(n: u16) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, n))
}

/// The address, or the name of the shared bucket it stands for.
pub fn label(ip: IpAddr) -> String {
    match ip {
        NO_PEER => "-".into(),
        INVALID_FORWARDED => "invalid-forwarded".into(),
        TRUSTED_ONLY => "trusted-only-forwarded".into(),
        ip => ip.to_string(),
    }
}

/// The configuration holds plain networks: names such as `cloudflare` are resolved when it is read.
pub fn trusted_networks(cfg: &Config) -> Vec<IpNet> {
    cfg.strings("trusted_proxies").unwrap_or_default().iter().filter_map(|net| net.parse().ok()).collect()
}

pub fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let Some(peer) = peer.map(|ip| ip.to_canonical()) else { return NO_PEER };
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(&peer) {
        return peer;
    }
    let entries = |name: &str| -> Vec<Option<IpAddr>> {
        let values = headers.get_all(name).iter();
        values.flat_map(|v| v.to_str().unwrap_or("?").split(',').map(parse_ip).collect::<Vec<_>>()).collect()
    };
    let forwarded = entries("x-forwarded-for");
    if !forwarded.is_empty() {
        let found = forwarded.iter().rev().flatten().find(|ip| !is_trusted(ip));
        let bucket = if forwarded.contains(&None) { INVALID_FORWARDED } else { TRUSTED_ONLY };
        return found.copied().unwrap_or(bucket);
    }
    match entries("cf-connecting-ip")[..] {
        [] => peer,
        [Some(ip)] => ip,
        _ => INVALID_FORWARDED,
    }
}

fn parse_ip(text: &str) -> Option<IpAddr> {
    let ip = text.trim().parse::<IpAddr>().ok()?.to_canonical();
    (![NO_PEER, INVALID_FORWARDED, TRUSTED_ONLY].contains(&ip)).then_some(ip)
}

/// Every base URL this instance answers under, primary first. A primary on `localhost` also answers on `127.0.0.1`.
pub fn base_urls(app: &SharedApp) -> Vec<String> {
    let mut urls = app.cfg.public_urls();
    let literal = urls.first().and_then(|u| u.strip_prefix("http://localhost")).map(|p| format!("http://127.0.0.1{p}"));
    if let Some(url) = literal.filter(|u| !urls.contains(u)) {
        urls.push(url);
    }
    urls
}

/// The base URL that the `Host` header names; the primary one for an unknown host.
pub fn base_for(app: &SharedApp, headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).or(uri.authority().map(|a| a.as_str()));
    let urls = base_urls(app);
    let named = host.and_then(|host| urls.iter().find(|url| serves(url, host)));
    named.or(urls.first()).cloned()
}

fn serves(base: &str, host: &str) -> bool {
    let Ok(base) = Url::parse(base) else { return false };
    let Ok(asked) = Url::parse(&format!("{}://{host}", base.scheme())) else { return false };
    asked.path() == "/"
        && asked.username().is_empty()
        && base.host() == asked.host()
        && base.port_or_known_default() == asked.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    fn ip(peer: &str, headers: &[(&'static str, &str)]) -> String {
        let trusted = trusted_networks(&test_config(json!({"trusted_proxies": ["10.0.0.0/8", "::1/128"]})));
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.append(*k, v.parse().unwrap());
        }
        label(client_ip(peer.parse().ok(), &map, &trusted))
    }

    #[test]
    fn forwarding_headers_count_only_from_trusted_peers() {
        assert_eq!(ip("", &[]), "-");
        assert_eq!(ip("8.8.8.8", &[("x-forwarded-for", "1.1.1.1")]), "8.8.8.8");
        assert_eq!(ip("10.0.0.1", &[]), "10.0.0.1");
        assert_eq!(ip("::ffff:10.0.0.1", &[("x-forwarded-for", "9.9.9.9, 1.1.1.1, 10.2.2.2")]), "1.1.1.1");
    }

    #[test]
    fn repeated_and_broken_headers() {
        let xff = "x-forwarded-for";
        assert_eq!(ip("10.0.0.1", &[(xff, "1.1.1.1"), (xff, "junk, 10.0.0.9")]), "1.1.1.1");
        assert_eq!(ip("10.0.0.1", &[(xff, "junk, 10.0.0.9")]), "invalid-forwarded");
        assert_eq!(ip("10.0.0.1", &[(xff, "fe80::1%eth0")]), "invalid-forwarded");
        assert_eq!(ip("10.0.0.1", &[(xff, "100::2")]), "invalid-forwarded");
        assert_eq!(ip("::1", &[(xff, "10.0.0.8, 10.0.0.9")]), "trusted-only-forwarded");
        let cf = "cf-connecting-ip";
        assert_eq!(ip("10.0.0.1", &[(cf, "1.1.1.1")]), "1.1.1.1");
        assert_eq!(ip("10.0.0.1", &[(cf, "1.1.1.1"), (cf, "1.1.1.2")]), "invalid-forwarded");
        assert_eq!(ip("10.0.0.1", &[(cf, "x")]), "invalid-forwarded");
        assert_eq!(ip("10.0.0.1", &[(cf, "1.1.1.1"), (xff, "2.2.2.2")]), "2.2.2.2");
    }

    #[test]
    fn host_selects_the_issuer() {
        let app = App::for_tests(test_config(json!({"public_url_aliases": ["https://alias.example.com:8443"]})));
        let base = |host: &str| {
            let headers = HeaderMap::from_iter([(header::HOST, host.parse().unwrap())]);
            base_for(&app, &headers, &Uri::from_static("/")).unwrap()
        };
        assert_eq!(base("CRABWIRE.example.com:443"), "https://crabwire.example.com");
        assert_eq!(base("alias.example.com:8443"), "https://alias.example.com:8443");
        assert_eq!(base("alias.example.com"), "https://crabwire.example.com");
        assert_eq!(base("evil.example/x"), "https://crabwire.example.com");
        let local = App::for_tests(test_config(json!({"public_url": "http://localhost:8870"})));
        let headers = HeaderMap::from_iter([(header::HOST, "127.0.0.1:8870".parse().unwrap())]);
        assert_eq!(base_for(&local, &headers, &Uri::from_static("/")).unwrap(), "http://127.0.0.1:8870");
    }
}
