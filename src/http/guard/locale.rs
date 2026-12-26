//! Language negotiation for HTML: `?lang=`, the cookie, `Accept-Language`, the configured default, English.

use axum::http::{HeaderMap, header};
use url::form_urlencoded;

pub const COOKIE: &str = "crabwire-locale";

/// Languages of the console; `NAMES` in `web/js/i18n.js` has the same.
pub const LANGUAGES: &[&str] = &[
    "en", "zh-Hans", "zh-Hant", "ja", "ko", "es", "pt", "fr", "de", "it", "nl", "pl", "ru", "uk", "tr", "ar", "hi",
    "id", "vi", "th",
];

/// Negotiated language tag, inserted by the middleware.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Locale(pub &'static str);

/// The supported language a tag stands for.
pub fn supported(tag: &str) -> Option<&'static str> {
    let tag = tag.trim().to_ascii_lowercase();
    let mut subtags = tag.split('-');
    let primary = subtags.next()?;
    let rest: Vec<&str> = subtags.collect();
    let well_formed = (2..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_lowercase())
        && rest.iter().all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !well_formed {
        return None;
    }
    if primary == "zh" {
        let traditional = matches!(rest.first(), Some(&("hant" | "tw" | "hk" | "mo")));
        return Some(if traditional { "zh-Hant" } else { "zh-Hans" });
    }
    LANGUAGES.iter().copied().find(|l| *l == primary)
}

/// The valid `?lang=` of a query string.
pub fn requested(query: Option<&str>) -> Option<&'static str> {
    form_urlencoded::parse(query?.as_bytes()).find(|(k, _)| k == "lang").and_then(|(_, v)| supported(&v))
}

pub fn negotiate(headers: &HeaderMap, query: Option<&str>, default: Option<&str>) -> Locale {
    let chosen = requested(query)
        .or_else(|| cookie(headers, COOKIE).and_then(|v| supported(&v)))
        .or_else(|| preferred(headers))
        .or_else(|| default.and_then(supported));
    Locale(chosen.unwrap_or("en"))
}

fn preferred(headers: &HeaderMap) -> Option<&'static str> {
    let value = headers.get(header::ACCEPT_LANGUAGE)?.to_str().ok()?;
    let mut best: Option<(f32, &'static str)> = None;
    for part in value.split(',') {
        let mut fields = part.split(';');
        let Some(tag) = fields.next().and_then(supported) else { continue };
        let q = fields.find_map(|f| f.trim().strip_prefix("q=")).map_or(Some(1.0), |q| q.trim().parse().ok());
        let Some(q) = q.filter(|q| *q > 0.0 && *q <= 1.0) else { continue };
        if best.is_none_or(|(top, _)| q > top) {
            best = Some((q, tag));
        }
    }
    best.map(|(_, tag)| tag)
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut pairs = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'));
    pairs.find_map(|p| p.trim().strip_prefix(name)?.strip_prefix('=').map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priorities_and_tags() {
        let h = HeaderMap::from_iter([
            (header::COOKIE, "a=b; crabwire-locale=fr".parse().unwrap()),
            (header::ACCEPT_LANGUAGE, "xx, es;q=0.4, zh-TW;q=0.8, de;q=0.8, ja;q=7".parse().unwrap()),
        ]);
        assert_eq!(negotiate(&h, Some("x=1&lang=ko-KR"), None).0, "ko");
        assert_eq!(negotiate(&h, Some("lang=nope"), None).0, "fr");
        let mut only_accept = h.clone();
        only_accept.remove(header::COOKIE);
        assert_eq!(negotiate(&only_accept, None, None).0, "zh-Hant");
        assert_eq!(negotiate(&HeaderMap::new(), None, Some("de")).0, "de");
        assert_eq!(negotiate(&HeaderMap::new(), None, None).0, "en");
        assert_eq!(supported("zh-CN"), Some("zh-Hans"));
        assert_eq!(supported("pt-BR"), Some("pt"));
        assert_eq!(supported("e_n"), None);
    }
}
