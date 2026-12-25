//! Handles that the console set, and how far each companion was read.

use crate::{Error, Result, app::SharedApp, util};
use rusqlite::{OptionalExtension, params};
use serde_json::json;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS imessage_cursors (
    block TEXT NOT NULL, companion TEXT NOT NULL, handles TEXT NOT NULL, position INTEGER NOT NULL,
    PRIMARY KEY (block, companion)
) WITHOUT ROWID;
";

pub const MAX_HANDLES: usize = 8;

/// `+<country><number>` or a lowercase email address.
pub fn normalise(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.contains('@') {
        let mail = raw.to_lowercase();
        let (user, host) = mail.split_once('@')?;
        let plain = !mail.contains(|c: char| c.is_whitespace() || c.is_control() || ",;<>\"".contains(c));
        let dotted = host.contains('.') && host.split('.').all(|part| !part.is_empty());
        return (plain && !user.is_empty() && !host.contains('@') && dotted && mail.len() <= 254).then_some(mail);
    }
    let bare: String = raw.chars().filter(|c| !c.is_whitespace() && !"()-./".contains(*c)).collect();
    let digits = bare.strip_prefix('+').unwrap_or(&bare);
    let valid =
        (7..=15).contains(&digits.len()) && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| format!("+{digits}"))
}

/// All of `raw` normalised and without repeats, or an error that names no handle.
pub fn normalise_all<'a>(raw: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for handle in raw {
        let handle = normalise(handle).ok_or_else(|| {
            Error::invalid("A handle is a phone number with its country code, like +15551234567, or an email address.")
        })?;
        if !out.contains(&handle) {
            out.push(handle);
        }
    }
    if out.len() > MAX_HANDLES {
        return Err(Error::invalid(format!("At most {MAX_HANDLES} handles are possible.")));
    }
    Ok(out)
}

/// Key-value namespaces, with the block's name as the key.
const HANDLES: &str = "imessage_handles";
const LAST_MESSAGE: &str = "imessage_last_message_at";

/// Handles saved in the console, which win over the configured ones.
pub fn saved_handles(app: &SharedApp, block: &str) -> Result<Option<Vec<String>>> {
    Ok(app.store.kv_get(HANDLES, block)?.and_then(|raw| serde_json::from_str(&raw).ok()))
}

/// Saves the handles. Reading starts over, because the position belongs to a set of handles.
pub fn save_handles(app: &SharedApp, block: &str, handles: &[String]) -> Result<()> {
    app.store.with(|c| Ok(c.execute("DELETE FROM imessage_cursors WHERE block=?1", [block])?))?;
    app.store.kv_set(HANDLES, block, &json!(handles).to_string())
}

fn fingerprint(handles: &[String]) -> String {
    let mut sorted = handles.to_vec();
    sorted.sort();
    util::sha256_hex(sorted.join("\n"))
}

/// Last row read on this companion with these handles; 0 to begin with the newest.
pub fn cursor(app: &SharedApp, block: &str, companion: &str, handles: &[String]) -> Result<i64> {
    let sql = "SELECT position FROM imessage_cursors WHERE block=?1 AND companion=?2 AND handles=?3";
    let args = params![block, companion, fingerprint(handles)];
    app.store.with(|c| Ok(c.query_row(sql, args, |r| r.get(0)).optional()?.unwrap_or(0)))
}

/// Moves the position forward, never back.
pub fn advance(app: &SharedApp, block: &str, companion: &str, handles: &[String], position: i64) -> Result<()> {
    let sql = "INSERT INTO imessage_cursors (block, companion, handles, position) VALUES (?1,?2,?3,?4)
               ON CONFLICT (block, companion) DO UPDATE SET handles=excluded.handles,
               position=iif(handles=excluded.handles, max(position, excluded.position), excluded.position)";
    let args = params![block, companion, fingerprint(handles), position];
    app.store.with(|c| Ok(c.execute(sql, args)?)).map(drop)
}

/// Unix time of the newest message, or null.
pub fn last_message_at(app: &SharedApp, block: &str) -> Option<f64> {
    app.store.kv_get(LAST_MESSAGE, block).ok().flatten()?.parse().ok()
}

pub fn note_message(app: &SharedApp, block: &str, at: f64) -> Result<()> {
    app.store.kv_set(LAST_MESSAGE, block, &at.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn handles_are_normalised() {
        for (raw, want) in [
            ("+1 (555) 123-4567", Some("+15551234567")),
            ("49 30.1234567", Some("+49301234567")),
            (" Me@Example.COM ", Some("me@example.com")),
            ("+0123456789", None),
            ("123456", None),
            ("+1234567890123456", None),
            ("+1555abc4567", None),
            ("++15551234567", None),
            ("me@example", None),
            ("me@@example.com", None),
            ("me you@example.com", None),
            ("@example.com", None),
            ("", None),
        ] {
            assert_eq!(normalise(raw).as_deref(), want, "{raw}");
        }
        assert_eq!(normalise_all(["15551234567", "+1 555 123 4567"]).unwrap(), ["+15551234567"]);
        let nine: Vec<String> = (0..9).map(|n| format!("+1555123456{n}")).collect();
        assert!(normalise_all(nine.iter().map(String::as_str)).is_err());
    }

    #[test]
    fn positions_belong_to_a_companion_and_its_handles() {
        let app = App::for_tests(test_config(json!({})));
        let (one, two) = (vec!["+15551234567".to_string()], vec!["me@example.com".to_string()]);
        let at = |mac: &str, handles: &[String]| cursor(&app, "imessage", mac, handles).unwrap();
        let to = |mac: &str, handles: &[String], n| advance(&app, "imessage", mac, handles, n).unwrap();
        to("mac", &one, 10);
        to("mac", &one, 7);
        assert_eq!((at("mac", &one), at("other", &one), at("mac", &two)), (10, 0, 0));
        to("mac", &two, 3);
        assert_eq!((at("mac", &one), at("mac", &two)), (0, 3));
        save_handles(&app, "imessage", &one).unwrap();
        assert_eq!(at("mac", &two), 0);
        assert_eq!(saved_handles(&app, "imessage").unwrap(), Some(one));
    }
}
