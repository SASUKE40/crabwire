//! One-time codes that turn into device keys.

use super::{devices, manifest::Declaration};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::audit,
    types::Caller,
    util::{self, random_bytes, sha256_hex},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const TTL_S: f64 = 600.0;

/// Uppercase letters and digits only, so that case, spaces and dashes do not matter.
fn normalise(code: &str) -> Option<String> {
    if code.chars().count() > 32 {
        return None;
    }
    let code: String = code.to_uppercase().chars().filter(char::is_ascii_alphanumeric).collect();
    (code.len() == 10).then_some(code)
}

/// `{code, url, expires_in_s}`. Only the hash of the code is stored.
pub fn mint(app: &SharedApp, who: &Caller) -> Result<Value> {
    let url = app.cfg.public_url().ok_or_else(|| {
        Error::invalid("Set public_url (or CRABWIRE_PUBLIC_URL) first; a companion needs an address to connect to.")
    })?;
    // 256 is a multiple of 32, so the choice is uniform.
    let code: String = random_bytes::<10>().iter().map(|b| ALPHABET[usize::from(b % 32)] as char).collect();
    let now = util::now();
    app.store.tx(|tx| {
        tx.execute("DELETE FROM companion_codes WHERE expires_at<=?1", [now])?;
        tx.execute("INSERT INTO companion_codes VALUES (?1,?2)", params![sha256_hex(&code), now + TTL_S])?;
        Ok(())
    })?;
    audit::record(app, audit::Entry::by(who, "companion", "companion_code"));
    Ok(json!({"code": format!("{}-{}", &code[..5], &code[5..]), "url": url, "expires_in_s": TTL_S as u64}))
}

fn refused() -> Error {
    Error::unauthorized("Pairing code expired or invalid.")
}

fn usable(c: &Connection, hash: &str) -> Result<bool> {
    let sql = "SELECT EXISTS(SELECT 1 FROM companion_codes WHERE hash=?1 AND expires_at>?2)";
    Ok(c.query_row(sql, params![hash, util::now()], |r| r.get(0))?)
}

/// Exchanges a code for `{companion_id, device_key}`. A bad declaration leaves the code usable.
pub fn redeem(app: &SharedApp, body: &Value, address: Option<&str>) -> Result<Value> {
    let code = body.get("code").and_then(Value::as_str).and_then(normalise).ok_or_else(refused)?;
    let hash = sha256_hex(code);
    if !app.store.with(|c| usable(c, &hash))? {
        return Err(refused());
    }
    let declared: Declaration = super::manifest::parse(body)?;
    let id = format!("cmp_{}", hex::encode(random_bytes::<12>()));
    let key = format!("cwd_{}", util::token(32));
    app.store.tx(|tx| {
        if !usable(tx, &hash)? {
            return Err(refused());
        }
        tx.execute("DELETE FROM companion_codes WHERE hash=?1", [&hash])?;
        devices::insert(tx, &id, &sha256_hex(&key), &declared, address)
    })?;
    app.bus.emit(Event::Changed { topic: "connections" });
    Ok(json!({"companion_id": id, "device_key": key}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    fn declaration(code: &str) -> Value {
        json!({"code": code, "name": "Laptop", "platform": "linux", "capabilities": []})
    }

    #[test]
    fn codes_work_once_in_any_spelling() {
        let app = App::for_tests(test_config(json!({})));
        let minted = mint(&app, &Caller::system("test")).unwrap();
        assert_eq!((&minted["url"], &minted["expires_in_s"]), (&json!("https://crabwire.example.com"), &json!(600)));
        let code = minted["code"].as_str().unwrap().to_lowercase().replace('-', " ");
        let mut bad = declaration(&code);
        bad["name"] = json!("");
        assert_eq!(redeem(&app, &bad, None).unwrap_err().status, 400);
        let paired = redeem(&app, &declaration(&code), None).unwrap();
        let key = paired["device_key"].as_str().unwrap();
        assert_eq!(devices::by_key(&app, key).unwrap().unwrap().id, paired["companion_id"]);
        assert_eq!(redeem(&app, &declaration(&code), None).unwrap_err().status, 401);
        let stored: String =
            app.store.with(|c| Ok(c.query_row("SELECT key_hash FROM companions", [], |r| r.get(0))?)).unwrap();
        assert_ne!(stored, key);
    }

    #[test]
    fn expired_and_malformed_codes_are_refused() {
        let app = App::for_tests(test_config(json!({})));
        let code = mint(&app, &Caller::system("test")).unwrap()["code"].clone();
        app.store.with(|c| Ok(c.execute("UPDATE companion_codes SET expires_at=?1", [util::now()])?)).unwrap();
        for code in [code, json!(7), json!("ABC"), json!("A".repeat(33)), json!(null)] {
            let mut body = declaration("");
            body["code"] = code;
            assert_eq!(redeem(&app, &body, None).unwrap_err().status, 401);
        }
    }
}
