//! Public addresses: rules, hosted platforms and the choice between sources.

use super::{
    env::{self, Env},
    error,
};
use crate::Result;
use url::{Host, Url};

/// `localhost` and literal loopback addresses.
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Checks a public URL and returns it without a trailing slash, host in lower case. `key` names it in the error.
pub fn normalise(key: &str, raw: &str) -> Result<String> {
    let bad = |rule: &str| error(format!("{key} {rule}"));
    let raw = raw.trim().trim_end_matches('/');
    if raw.contains(|c: char| c == '\\' || c.is_whitespace() || c.is_control()) {
        return Err(bad("must not contain a backslash, spaces or control characters."));
    }
    let url = Url::parse(raw).map_err(|_| bad("must be a full URL such as https://crabwire.example.com."))?;
    let loopback = match url.host() {
        Some(Host::Domain(d)) => d == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(bad("must name a host.")),
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(bad("must use https; http is only for localhost."));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("must not contain a query or a fragment."));
    }
    let authority = raw.split_once("://").map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""));
    if authority.contains('@') {
        return Err(bad("must not contain a user name or password."));
    }
    if url.port() == Some(0) {
        return Err(bad("must not use port 0."));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The address from the environment or the hosting platform, used when the file has no `public_url` key.
pub fn from_env(env: &Env) -> Result<Option<String>> {
    for name in ["CRABWIRE_PUBLIC_URL", "PUBLIC_URL"] {
        if let Some(url) = env::get(env, name) {
            return normalise(name, url).map(Some);
        }
    }
    let host = |name: &str| env::get(env, name).map(|h| (name.to_string(), format!("https://{h}")));
    let found = match env::get(env, "CRABWIRE_DEPLOY_PLATFORM") {
        Some("fly") => host("FLY_APP_NAME").map(|(name, url)| (name, format!("{url}.fly.dev"))),
        Some("render") => env::get(env, "RENDER_EXTERNAL_URL").map(|u| ("RENDER_EXTERNAL_URL".into(), u.into())),
        Some("koyeb") => host("KOYEB_PUBLIC_DOMAIN"),
        Some("railway") => host("RAILWAY_PUBLIC_DOMAIN"),
        _ => None,
    };
    match (found, env::get(env, "CRABWIRE_DEPLOY_PLATFORM")) {
        (Some((name, url)), _) => normalise(&name, &url).map(Some),
        // A platform has to name a real address: nobody can reach a loopback one there.
        (None, Some("fly" | "render" | "koyeb" | "railway")) => Ok(None),
        (None, _) => compose_origin(env),
    }
}

/// `CRABWIRE_COMPOSE_ORIGIN`: where the host reaches this container.
pub fn compose_origin(env: &Env) -> Result<Option<String>> {
    const NAME: &str = "CRABWIRE_COMPOSE_ORIGIN";
    let Some(raw) = env::get(env, NAME) else { return Ok(None) };
    let url = normalise(NAME, raw)?;
    let host = host_of(&url).unwrap_or_default();
    if is_loopback(&host) { Ok(Some(url)) } else { Err(error(format!("{NAME} must use a loopback host."))) }
}

pub fn host_of(url: &str) -> Option<String> {
    Url::parse(url).ok()?.host_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn url_rules() {
        for (raw, want) in [
            (" https://Hub.Example.com/ ", "https://hub.example.com"),
            ("https://hub.example.com:443//", "https://hub.example.com"),
            ("https://hub.example.com:8443", "https://hub.example.com:8443"),
            ("http://localhost:8870", "http://localhost:8870"),
            ("http://127.0.0.1:1", "http://127.0.0.1:1"),
            ("http://[::1]:1/", "http://[::1]:1"),
        ] {
            assert_eq!(normalise("public_url", raw).unwrap(), want);
        }
        for bad in [
            "http://192.168.0.2",
            "http://example.com",
            "http://localhost.evil.com",
            "https://a.example?x=1",
            "https://a.example/?",
            "https://a.example/#",
            "https://me:pw@a.example",
            "https://@a.example",
            "https://a.example\\@b.example",
            "https://a.example:0",
            "ftp://a.example",
            "a.example",
            "https://",
            "",
        ] {
            assert!(normalise("public_url", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn platforms_name_their_address() {
        let of = |pairs: &[(&str, &str)]| from_env(&env(pairs)).unwrap();
        assert_eq!(of(&[("CRABWIRE_DEPLOY_PLATFORM", "fly"), ("FLY_APP_NAME", "hub")]).unwrap(), "https://hub.fly.dev");
        let render = [("CRABWIRE_DEPLOY_PLATFORM", "render"), ("RENDER_EXTERNAL_URL", "https://hub.onrender.com")];
        assert_eq!(of(&render).unwrap(), "https://hub.onrender.com");
        let railway = [("CRABWIRE_DEPLOY_PLATFORM", "railway"), ("RAILWAY_PUBLIC_DOMAIN", "hub.up.railway.app")];
        assert_eq!(of(&railway).unwrap(), "https://hub.up.railway.app");
        assert_eq!(of(&[("CRABWIRE_DEPLOY_PLATFORM", "koyeb")]), None);
        assert_eq!(
            of(&[("PUBLIC_URL", "https://b.example"), ("CRABWIRE_PUBLIC_URL", "")]).unwrap(),
            "https://b.example"
        );
        let origin = ("CRABWIRE_COMPOSE_ORIGIN", "http://localhost:9");
        assert_eq!(of(&[origin]).unwrap(), "http://localhost:9");
        assert_eq!(of(&[origin, ("CRABWIRE_DEPLOY_PLATFORM", "compose")]).unwrap(), "http://localhost:9");
        let fly = ("CRABWIRE_DEPLOY_PLATFORM", "fly");
        assert_eq!(of(&[origin, fly, ("FLY_APP_NAME", "hub")]).unwrap(), "https://hub.fly.dev");
        assert_eq!(of(&[origin, fly]), None, "the container's own address does not hide a missing one");
        assert!(from_env(&env(&[("CRABWIRE_COMPOSE_ORIGIN", "https://hub.example.com")])).is_err());
    }
}
