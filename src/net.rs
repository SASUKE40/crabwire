//! Outbound HTTP. [`Net::api`] talks to operator-configured services; [`Net::public`] is for addresses a
//! caller supplied and refuses anything that is not a public host, checked on the address actually dialled.

use crate::error::{Error, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use url::{Host, Url};

pub struct Net {
    /// Follows no redirects, any address.
    pub api: reqwest::Client,
    /// Follows no redirects, public addresses only.
    pub public: reqwest::Client,
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            // One private answer poisons the whole name: mixed answers are how rebinding attacks look.
            if found.is_empty() || found.iter().any(|a| !is_public(a.ip())) {
                return Err("destination is not a public address".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

impl Net {
    pub fn new() -> Result<Self> {
        let base = || {
            reqwest::Client::builder()
                .user_agent(concat!("crabwire/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
        };
        Ok(Self {
            api: base().build()?,
            // A proxy would resolve the name itself and bypass the check above.
            public: base().no_proxy().dns_resolver(Arc::new(PublicOnly)).build()?,
        })
    }
}

/// Validates a caller-supplied HTTPS destination before any connection. IP literals never reach the resolver,
/// so they are checked here.
pub fn check_public_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| Error::invalid("not a valid URL"))?;
    if url.scheme() != "https" {
        return Err(Error::invalid("the URL must use https"));
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(Error::invalid("the URL must not contain credentials or a fragment"));
    }
    if url.port_or_known_default() != Some(443) {
        return Err(Error::invalid("the URL must use port 443"));
    }
    let ok = match url.host() {
        Some(Host::Ipv4(ip)) => is_public(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => is_public(IpAddr::V6(ip)),
        Some(Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d.contains('.') && !["localhost", "local", "internal"].iter().any(|s| d.ends_with(&format!(".{s}")))
        }
        None => false,
    };
    if ok { Ok(url) } else { Err(Error::invalid("the URL must point at a public host")) }
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let v4 = |hi: u16, lo: u16| public_v4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return public_v4(mapped);
    }
    match s[0] {
        0x64 if s[1] == 0xff9b && s[2..6] == [0; 4] => v4(s[6], s[7]), // NAT64
        0x2002 => v4(s[1], s[2]),                                      // 6to4
        0x2001 if s[1] < 0x200 || s[1] == 0xdb8 => false,              // special purpose, documentation
        0x3fff if s[1] < 0x1000 => false,                              // documentation
        first => first & 0xe000 == 0x2000,                             // global unicast only
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "192.168.1.1",
            "224.0.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111", "64:ff9b::101:101"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn public_urls() {
        assert!(check_public_url("https://hooks.example.com/x").is_ok());
        for bad in [
            "http://example.com",
            "https://localhost/",
            "https://127.0.0.1/",
            "https://a:b@example.com/",
            "https://example.com:8443/",
            "https://metadata.google.internal/",
            "https://[::1]/",
            "https://2130706433/",
        ] {
            assert!(check_public_url(bad).is_err(), "{bad}");
        }
    }
}
