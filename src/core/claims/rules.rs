//! What the owner may type into a claim form, per kind. Messages never repeat the value.

use super::Kind;
use crate::{Error, Result, net, util};
use std::net::IpAddr;
use url::{Host, Url};

const MAX_LINE: usize = 8 * 1024;
const MAX_TEXT: usize = 64 * 1024;

fn refuse(message: &str) -> Error {
    Error::new(400, "claim_input", message)
}

/// Returns the value in the form that is stored.
pub fn check(kind: Kind, raw: &str) -> Result<String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(refuse("Enter a value."));
    }
    match kind {
        Kind::Pem | Kind::Json if value.len() > MAX_TEXT => Err(refuse("The value is larger than 64 KiB.")),
        Kind::Pem => rewrap_pem(value).ok_or_else(|| refuse("Paste the whole PEM text with its BEGIN and END lines.")),
        Kind::Json => {
            let valid = serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok();
            valid.then(|| value.to_string()).ok_or_else(|| refuse("The value is not valid JSON."))
        }
        _ if value.len() > MAX_LINE => Err(refuse("The value is larger than 8 KiB.")),
        _ if value.contains(char::is_control) => Err(refuse("Enter the value on one line.")),
        Kind::Id if !value.bytes().all(|b| b.is_ascii_digit()) => Err(refuse("Enter the numeric id, digits only.")),
        Kind::Url | Kind::PrivateUrl => check_url(value, kind == Kind::PrivateUrl).map(|()| value.to_string()),
        Kind::WebhookSecret | Kind::WebhookKey if value.chars().count() < 16 => {
            Err(refuse("Use a value of at least 16 characters."))
        }
        Kind::Approval if value != "approve" => Err(refuse("Use the button on the page to approve.")),
        _ => Ok(value.to_string()),
    }
}

fn check_url(text: &str, private_ok: bool) -> Result<()> {
    if text.contains(|c: char| c.is_whitespace() || c == '\\' || c == '#') {
        return Err(refuse("The URL must not contain spaces, backslashes or a # part."));
    }
    let url = Url::parse(text).ok().filter(|u| u.scheme() == "https");
    let url = url.ok_or_else(|| refuse("Enter a full URL that starts with https://."))?;
    if !url.username().is_empty() || url.password().is_some() || url.port() == Some(0) {
        return Err(refuse("The URL must not contain a user name, a password or port 0."));
    }
    let public = match url.host() {
        Some(Host::Ipv4(ip)) => net::is_public(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => net::is_public(IpAddr::V6(ip)),
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            if name.is_empty() || name.contains('%') {
                return Err(refuse("The URL has no usable host name."));
            }
            is_public_name(name)
        }
        None => return Err(refuse("The URL has no host name.")),
    };
    if public || private_ok { Ok(()) } else { Err(refuse("The URL must point at a public host.")) }
}

fn is_public_name(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or_default();
    name.contains('.')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && !last.bytes().all(|b| b.is_ascii_digit())
        && ![".localhost", ".local", ".internal", ".home.arpa"].iter().any(|s| name.ends_with(s))
}

/// Rebuilds every block with 64-character lines. Pasting often turns line breaks into spaces or `\n`.
fn rewrap_pem(text: &str) -> Option<String> {
    const BEGIN: &str = "-----BEGIN ";
    let text = text.replace("\\r", "").replace("\\n", "\n");
    let mut rest = text.trim();
    let mut out = String::new();
    while !rest.is_empty() {
        let (label, after) = rest.strip_prefix(BEGIN)?.split_once("-----")?;
        let (body, after) = after.split_once(&format!("-----END {label}-----"))?;
        let body: String = body.split_whitespace().collect();
        if label.is_empty() || body.is_empty() || util::b64_decode(&body).is_none() {
            return None;
        }
        out.push_str(&format!("{BEGIN}{label}-----\n"));
        for line in body.as_bytes().chunks(64) {
            out.push_str(&String::from_utf8_lossy(line));
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        rest = after.trim_start();
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_kinds() {
        assert_eq!(check(Kind::Token, "  tok en \n").unwrap(), "tok en");
        assert_eq!(check(Kind::Id, " 0042 ").unwrap(), "0042");
        assert!(check(Kind::Token, &"x".repeat(MAX_LINE)).is_ok());
        for (kind, bad) in [
            (Kind::Token, "   "),
            (Kind::Token, "a\nb"),
            (Kind::Token, &"x".repeat(MAX_LINE + 1)),
            (Kind::Id, "12a"),
            (Kind::Id, "-1"),
            (Kind::WebhookSecret, "fifteen-letters"),
            (Kind::WebhookKey, "short"),
            (Kind::Approval, "yes"),
        ] {
            let e = check(kind, bad).unwrap_err();
            assert_eq!((e.status, e.code), (400, "claim_input"), "{kind:?}");
        }
        assert!(check(Kind::WebhookSecret, "sixteen-letters!").is_ok());
    }

    #[test]
    fn urls() {
        for ok in ["https://example.com/a?b=c", "https://example.com:8443/", "https://1.1.1.1/x"] {
            assert!(check(Kind::Url, ok).is_ok(), "{ok}");
        }
        for private in ["https://10.0.0.1/", "https://nas/", "https://box.local/x", "https://[::1]:9000/"] {
            assert!(check(Kind::Url, private).is_err(), "{private}");
            assert!(check(Kind::PrivateUrl, private).is_ok(), "{private}");
        }
        for bad in ["http://example.com", "https://u:p@example.com", "https://example.com/#x", "https://a b", "nope"] {
            assert!(check(Kind::PrivateUrl, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn multi_line_kinds() {
        let body = "QUJD".repeat(20);
        let want =
            format!("-----BEGIN PRIVATE KEY-----\n{}\n{}\n-----END PRIVATE KEY-----\n", &body[..64], &body[64..]);
        for pasted in [
            format!("-----BEGIN PRIVATE KEY----- {} {} -----END PRIVATE KEY-----", &body[..10], &body[10..]),
            format!("-----BEGIN PRIVATE KEY-----\\n{body}\\n-----END PRIVATE KEY-----\\n"),
            format!("-----BEGIN PRIVATE KEY-----\r\n{body}\r\n-----END PRIVATE KEY-----"),
        ] {
            assert_eq!(check(Kind::Pem, &pasted).unwrap(), want);
        }
        for bad in ["QUJD", "-----BEGIN A-----\nQUJD\n-----END B-----", "-----BEGIN A-----\n!!\n-----END A-----"] {
            assert!(check(Kind::Pem, bad).is_err());
        }
        assert_eq!(check(Kind::Json, " {\"a\": 1}\n").unwrap(), "{\"a\": 1}");
        assert!(check(Kind::Json, "{a:1}").is_err());
        assert!(check(Kind::Json, &format!("\"{}\"", "x".repeat(MAX_TEXT))).is_err());
    }
}
