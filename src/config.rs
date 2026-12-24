//! Configuration: a merged YAML tree plus environment, read through typed accessors.
//! OWNER: config agent. The accessors below are frozen; loading, discovery, validation and migration are to be filled in.

use crate::{Error, Result};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

#[derive(Debug)]
pub struct Config {
    /// Final merged tree (environment discovery < base file < overlay).
    pub root: Value,
    /// Process environment merged with the instance `.env`. Use [`Config::env`], never `std::env`, in modules.
    pub env: BTreeMap<String, String>,
    /// Instance directory (`--dir`), if any.
    pub dir: Option<PathBuf>,
    /// Set while a tunnel overrides the public address.
    pub public_url_override: RwLock<Option<String>>,
    /// Names of variables a half-configured integration still needs, by block type.
    pub missing_env: BTreeMap<String, Vec<String>>,
}

/// One configured, enabled block.
#[derive(Debug, Clone)]
pub struct BlockCfg {
    pub name: String,
    /// Block type (`use:`).
    pub kind: String,
    pub raw: Value,
}

impl BlockCfg {
    pub fn get(&self, path: &str) -> Option<&Value> {
        lookup(&self.raw, path)
    }
    pub fn str(&self, path: &str) -> Option<&str> {
        self.get(path)?.as_str().filter(|s| !s.is_empty())
    }
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(self.raw.clone()).map_err(|e| Error::invalid(format!("blocks.{}: {e}", self.name)))
    }
}

fn lookup<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |v, key| v.get(key)).filter(|v| !v.is_null())
}

impl Config {
    /// Builds a config from an already merged tree. Used by tests.
    pub fn from_value(root: Value, env: BTreeMap<String, String>) -> Self {
        Self { root, env, dir: None, public_url_override: RwLock::new(None), missing_env: BTreeMap::new() }
    }

    /// Loads base file, overlay, `.env` and environment as described in docs/spec/22-config-cli.md.
    pub fn load(_dir: Option<&Path>) -> Result<Self> {
        Err(Error::internal("config loading is not implemented"))
    }

    pub fn get(&self, path: &str) -> Option<&Value> {
        lookup(&self.root, path)
    }
    pub fn str(&self, path: &str) -> Option<&str> {
        self.get(path)?.as_str().filter(|s| !s.is_empty())
    }
    pub fn bool(&self, path: &str, default: bool) -> bool {
        self.get(path).and_then(Value::as_bool).unwrap_or(default)
    }
    pub fn f64(&self, path: &str, default: f64) -> f64 {
        self.get(path).and_then(Value::as_f64).unwrap_or(default)
    }
    pub fn u64(&self, path: &str, default: u64) -> u64 {
        self.get(path).and_then(Value::as_u64).unwrap_or(default)
    }
    pub fn strings(&self, path: &str) -> Option<Vec<String>> {
        Some(self.get(path)?.as_array()?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
    }
    /// Non-empty environment value.
    pub fn env(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str).filter(|s| !s.trim().is_empty())
    }

    /// Primary public base URL without a trailing slash.
    pub fn public_url(&self) -> Option<String> {
        if let Some(url) = self.public_url_override.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(url);
        }
        self.str("public_url").map(|s| s.trim_end_matches('/').to_string())
    }
    /// Primary first, then `public_url_aliases`.
    pub fn public_urls(&self) -> Vec<String> {
        let mut out: Vec<String> = self.public_url().into_iter().collect();
        for alias in self.strings("public_url_aliases").unwrap_or_default() {
            let alias = alias.trim_end_matches('/').to_string();
            if !out.contains(&alias) {
                out.push(alias);
            }
        }
        out
    }
    pub fn data_dir(&self) -> PathBuf {
        let dir = PathBuf::from(self.str("data_dir").unwrap_or("data"));
        match &self.dir {
            Some(base) if dir.is_relative() => base.join(dir),
            _ => dir,
        }
    }
    /// Static bearer keys by agent name (`SWB_KEY_CLAUDE_CODE` is `claude-code`).
    pub fn static_keys(&self) -> BTreeMap<String, String> {
        self.env
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix("SWB_KEY_")?.to_lowercase().replace('_', "-"), v.trim())))
            .filter(|(name, key)| !name.is_empty() && !key.is_empty())
            .map(|(name, key)| (name, key.to_string()))
            .collect()
    }
    /// Enabled blocks in config order. `mcp` and `webhook` are always present unless disabled.
    pub fn blocks(&self) -> Vec<BlockCfg> {
        let mut out: Vec<BlockCfg> = vec![];
        let empty = serde_json::Map::new();
        let map = self.get("blocks").and_then(Value::as_object).unwrap_or(&empty);
        for (name, raw) in map {
            if raw.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let kind = raw.get("use").and_then(Value::as_str).unwrap_or(name).to_string();
            out.push(BlockCfg { name: name.clone(), kind, raw: raw.clone() });
        }
        for kind in ["mcp", "webhook"] {
            if !map.values().any(|b| b.get("use").and_then(Value::as_str) == Some(kind)) && !map.contains_key(kind) {
                out.push(BlockCfg { name: kind.into(), kind: kind.into(), raw: json!({"use": kind}) });
            }
        }
        out
    }
}

/// Test configuration: keys for `owner`, `claude` and `codex`, a public URL, no files.
#[doc(hidden)]
pub fn test_config(mut root: Value) -> Config {
    if root.get("public_url").is_none() {
        root["public_url"] = json!("https://swb.example.com");
    }
    let env = ["owner", "claude", "codex"]
        .map(|n| (format!("SWB_KEY_{}", n.to_uppercase()), format!("{n}-key-0123456789-0123456789")));
    Config::from_value(root, env.into())
}

/// Saves settings for a block chosen at run time (console, `connect`). They are merged under the file on the next
/// load, so the file wins. Emits `Event::Reload`.
pub fn save_block(_app: &crate::app::SharedApp, _name: &str, _settings: Value) -> Result<()> {
    Err(Error::new(501, "not_implemented", "saving block settings is not implemented"))
}
