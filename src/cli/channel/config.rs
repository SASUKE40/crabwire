//! Where the channel connects to (section B2).

use super::{log, unusable};
use crate::{
    Result,
    companion::state::{expand_home, home},
};
use serde::{Deserialize, Serialize};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};
use url::Url;

pub const PAIRED_AGENT: &str = "claude-code";
pub const PAIRING_FILE: &str = "pairing.json";
const NO_URL: &str = "Set CRABWIRE_URL to the base URL of your crabwire server";
const NOT_PAIRED: &str = "the channel has no server yet; run `crabwire channel-pair --url https://YOUR-SERVER`";

/// Holds the pairing file and, unless the environment says otherwise, the cursors.
pub fn channel_dir() -> PathBuf {
    home().join(".claude/channels/switchboard")
}

#[derive(Serialize, Deserialize)]
pub struct PairingFile {
    pub url: String,
    pub key: String,
}

pub struct Settings {
    /// Without a trailing slash.
    pub url: String,
    pub key: String,
    /// Mailbox to follow; the server tells when it is not set.
    pub agent: Option<String>,
    pub paired: bool,
    pub state: PathBuf,
}

impl Settings {
    /// A pairing file wins over the environment. One that cannot be used is an error, not a reason to go on.
    pub fn load(env: &dyn Fn(&str) -> Option<String>, dir: &Path) -> Result<Self> {
        let state =
            variable(env, "CHANNEL_STATE").filter(|s| !s.is_empty()).map_or(dir.to_path_buf(), |s| expand_home(&s));
        match std::fs::read(dir.join(PAIRING_FILE)) {
            Ok(bytes) => {
                let broken =
                    || unusable("the channel's pairing file cannot be used; run `crabwire channel-pair` again");
                let file: PairingFile = serde_json::from_slice(&bytes).map_err(|_| broken())?;
                let url = base(&file.url).ok_or_else(broken)?;
                let agent = Some(PAIRED_AGENT.to_string());
                if file.key.trim().is_empty() {
                    return Err(broken());
                }
                Ok(Self { url, key: file.key, agent, paired: true, state })
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let url = variable(env, "URL");
                let key = variable(env, "KEY").map(|k| k.trim().to_string()).unwrap_or_default();
                let agent = variable(env, "AGENT").map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
                let url = url.ok_or_else(|| unusable(NOT_PAIRED))?;
                let url = base(url.trim()).ok_or_else(|| unusable(NO_URL))?;
                if key.is_empty() {
                    return Err(unusable(NOT_PAIRED));
                }
                Ok(Self { url, key, agent, paired: false, state })
            }
            Err(_) => Err(unusable("the channel's pairing file cannot be read; check its permissions")),
        }
    }
}

fn base(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/');
    let parsed = Url::parse(url).ok()?;
    let plain = ["http", "https"].contains(&parsed.scheme()) && parsed.query().is_none() && parsed.fragment().is_none();
    plain.then(|| url.to_string())
}

/// `CRABWIRE_<name>`, else its old name. An empty new variable still counts.
fn variable(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(&format!("CRABWIRE_{name}")).or_else(|| {
        let old = env(&format!("SWITCHBOARD_{name}"))?;
        log(&format!("Use CRABWIRE_{name} in place of SWITCHBOARD_{name}."));
        Some(old)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(dir: &Path, vars: &[(&str, &str)]) -> Result<Settings> {
        Settings::load(&|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()), dir)
    }

    #[test]
    fn the_environment_applies_without_a_pairing_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings =
            load(dir.path(), &[("CRABWIRE_URL", "https://crabwire.example.com//"), ("SWITCHBOARD_KEY", "k")]).unwrap();
        assert_eq!((settings.url.as_str(), settings.key.as_str()), ("https://crabwire.example.com", "k"));
        assert!(!settings.paired && settings.agent.is_none() && settings.state == dir.path());
        let settings = load(
            dir.path(),
            &[
                ("CRABWIRE_URL", "http://a"),
                ("CRABWIRE_KEY", "k"),
                ("CRABWIRE_AGENT", "x"),
                ("CRABWIRE_CHANNEL_STATE", "/s"),
            ],
        );
        let settings = settings.unwrap();
        assert_eq!((settings.agent.as_deref(), settings.state), (Some("x"), "/s".into()));
        let message = |vars: &[(&str, &str)]| load(dir.path(), vars).err().unwrap().message;
        assert_eq!(message(&[("CRABWIRE_URL", ""), ("SWITCHBOARD_URL", "https://old"), ("CRABWIRE_KEY", "k")]), NO_URL);
        assert!(message(&[]).contains("channel-pair"));
        assert!(message(&[("CRABWIRE_URL", "https://a")]).contains("channel-pair"));
    }

    #[test]
    fn a_pairing_file_wins_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PAIRING_FILE);
        let vars = [("CRABWIRE_URL", "https://other"), ("CRABWIRE_KEY", "other"), ("CRABWIRE_AGENT", "other")];
        std::fs::write(&file, r#"{"url":"https://crabwire.example.com","key":"crabwire_x"}"#).unwrap();
        let settings = load(dir.path(), &vars).unwrap();
        assert_eq!(
            (settings.key.as_str(), settings.agent.as_deref(), settings.paired),
            ("crabwire_x", Some("claude-code"), true)
        );
        for bad in ["", "{}", r#"{"url":"nope","key":"x"}"#, r#"{"url":"https://a","key":""}"#] {
            std::fs::write(&file, bad).unwrap();
            assert!(load(dir.path(), &vars).is_err(), "{bad}");
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(load(dir.path(), &vars).is_err());
    }
}
