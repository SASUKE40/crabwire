//! Configuration: a merged YAML tree plus environment, read through typed accessors (docs/spec/22-config-cli.md).

use crate::{Error, Result, store::Store};
use env::Env;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, RwLock},
};

pub mod address;
mod check;
pub mod discover;
pub mod env;
mod tree;
mod v1;

pub use v1::migrate;

/// Every type `blocks::build` knows.
pub const BLOCK_KINDS: &[&str] = &[
    "mcp",
    "webhook",
    "slack",
    "discord",
    "telegram",
    "lark",
    "matrix",
    "wechat",
    "imessage",
    "github",
    "capy",
    "amp-cloud",
    "antigravity-cloud",
    "conductor",
    "cloud-session",
    "claude-routine",
    "grok-routine",
    "dots",
    "local",
];

/// Settings that `save_block` stored, by block name.
const STORED: &str = "block";
pub const DATABASE: &str = "crabwire.db";

#[derive(Debug)]
pub struct Config {
    /// Final merged tree (environment discovery < base file < overlay).
    pub root: Value,
    /// Process environment merged with the instance `.env`. Use [`Config::env`], never `std::env`, in modules.
    pub env: BTreeMap<String, String>,
    /// Instance directory (`--dir`, else worked out from the configuration file or the current directory).
    pub dir: Option<PathBuf>,
    /// Set while a tunnel overrides the public address.
    pub public_url_override: RwLock<Option<String>>,
    /// Names of variables a half-configured integration still needs, by block type.
    pub missing_env: BTreeMap<String, Vec<String>>,
    /// Configuration file in use, if any.
    pub file: Option<PathBuf>,
    /// Problems that do not stop the server; the status shows them.
    pub problems: Vec<String>,
    /// Settings saved at run time that this configuration was built with, by block name.
    pub stored: Vec<(String, String)>,
    /// Blocks that only those settings define.
    pub stored_only: Vec<String>,
}

/// How to load a configuration.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub dir: Option<PathBuf>,
    /// Containers read no `.env`.
    pub no_env_file: bool,
    pub address: Address,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Address {
    /// From the file or the environment.
    #[default]
    Configured,
    /// From a tunnel or `--public-url`.
    Fixed(String),
    /// A tunnel will supply it: checks that need it are left for the next load.
    Pending,
}

/// A problem in the configuration: status 400, so commands exit with code 2.
pub fn error(message: impl Into<String>) -> Error {
    Error::new(400, "config_error", message)
}

/// Logs a warning once per process.
fn warn_once(message: String) {
    static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
    if SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(message.clone()) {
        tracing::warn!("{message}");
    }
}

/// Expands a leading `~`.
fn expand_home(path: &str, env: &Env) -> PathBuf {
    match (path.strip_prefix('~'), env::get(env, "HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            Path::new(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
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
        Self {
            root,
            env,
            dir: None,
            public_url_override: RwLock::new(None),
            missing_env: BTreeMap::new(),
            file: None,
            problems: vec![],
            stored: vec![],
            stored_only: vec![],
        }
    }

    /// Loads base file, overlay, `.env` and environment as described in docs/spec/22-config-cli.md.
    pub fn load(dir: Option<&Path>) -> Result<Self> {
        Self::load_with(&Options { dir: dir.map(Path::to_path_buf), ..Default::default() })
    }

    pub fn load_with(options: &Options) -> Result<Self> {
        Self::load_from(options, &env::process(), &std::env::current_dir()?)
    }

    fn load_from(options: &Options, process: &Env, cwd: &Path) -> Result<Self> {
        let named = options.dir.as_ref().map(|d| cwd.join(d));
        let start = named.clone().unwrap_or_else(|| cwd.to_path_buf());
        let env = env::gather(process, (!options.no_env_file).then_some(start.as_path()))?;
        let file = tree::find(named.as_deref(), &env, cwd)?;
        let dir = match (&named, &file) {
            (None, Some(file)) => instance_of(file).unwrap_or(start),
            _ => start,
        };
        let mut root = tree::load(file.as_deref(), &dir, &env)?;
        if root.get("blocks").is_some_and(Value::is_null) {
            root["blocks"] = json!({});
        }
        let mut cfg = Self::from_value(root, env);
        cfg.file = file;
        if cfg.root.get("blocks").is_none() {
            let found = discover::run(&cfg.env);
            cfg.missing_env = found.missing;
            cfg.root["blocks"] = found.blocks.into();
        }
        check::run(&mut cfg)?;
        cfg.settle_address(&options.address)?;
        cfg.settle_data_dir(&dir, named.is_some(), cwd)?;
        cfg.dir = Some(dir);
        Ok(cfg)
    }

    fn settle_address(&mut self, address: &Address) -> Result<()> {
        if self.root.get("public_url").is_none()
            && let Some(url) = address::from_env(&self.env)?
        {
            self.root["public_url"] = url.into();
        }
        let raw = match self.root.get("public_url") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(address::normalise("public_url", s)?),
            Some(_) => return Err(error("public_url must be text.")),
        };
        self.root["public_url"] = raw.map_or(Value::Null, Value::from);
        self.settle_aliases()?;
        match address {
            Address::Configured => {}
            Address::Fixed(url) => {
                *self.public_url_override.write().unwrap_or_else(|e| e.into_inner()) =
                    Some(address::normalise("--public-url", url)?);
            }
            Address::Pending => return Ok(()),
        }
        if self.env("CRABWIRE_DEPLOY_PLATFORM").is_some() && self.public_url().is_none() {
            return Err(error("Set CRABWIRE_PUBLIC_URL to the public address of this deployment."));
        }
        check::addresses(self)
    }

    fn settle_aliases(&mut self) -> Result<()> {
        const KEY: &str = "public_url_aliases";
        let mut aliases = match self.root.get(KEY) {
            None | Some(Value::Null) => vec![],
            Some(Value::String(one)) => vec![address::normalise(KEY, one)?],
            Some(Value::Array(many)) => many
                .iter()
                .map(|v| address::normalise(KEY, v.as_str().ok_or_else(|| error(format!("{KEY} must list URLs.")))?))
                .collect::<Result<_>>()?,
            Some(_) => return Err(error(format!("{KEY} must list URLs."))),
        };
        let primary = self.str("public_url");
        if let Some(origin) = address::compose_origin(&self.env)?
            && primary.is_some_and(|p| p != origin)
            && !aliases.contains(&origin)
        {
            aliases.push(origin);
        }
        self.root[KEY] = json!(aliases);
        Ok(())
    }

    fn settle_data_dir(&mut self, dir: &Path, named: bool, cwd: &Path) -> Result<()> {
        let names = ["CRABWIRE_DATA_DIR", "CRABWIRE_DATA", "CRABWIRE_DEFAULT_DATA_DIR"];
        let chosen = self.str("data_dir").or_else(|| names.iter().find_map(|n| self.env(n)));
        let data = match chosen {
            Some(path) => dir.join(expand_home(path.trim(), &self.env)),
            None if self.env("CRABWIRE_DEPLOY_PLATFORM").is_some() => {
                return Err(error("Set CRABWIRE_DATA_DIR to a directory that survives restarts."));
            }
            None => self.default_data_dir(dir, named, cwd),
        };
        self.root["data_dir"] = data.to_str().ok_or_else(|| error("The data directory is not valid UTF-8."))?.into();
        Ok(())
    }

    /// `<instance>/data`, or the per-user directory where one is in use already or the instance is the home directory.
    fn default_data_dir(&self, dir: &Path, named: bool, cwd: &Path) -> PathBuf {
        let data = dir.join("data");
        let home = self.env("HOME").map(Path::new).filter(|_| !named);
        let Some(home) = home else { return data };
        let old = home.join(".local/share/switchboard");
        if self.file.is_none() && cwd == home {
            return old;
        }
        if !data.exists() && old.join(DATABASE).is_file() {
            warn_once(format!("Using the data in {}. Set data_dir to keep it there.", old.display()));
            return old;
        }
        data
    }

    /// Serves local clients when no public address is set: `localhost`, with the literal loopback address as alias.
    pub fn use_local_address(&mut self, host: &str, port: u16) {
        let literal = if host.contains(':') { "[::1]" } else { "127.0.0.1" };
        self.root["public_url"] = format!("http://localhost:{port}").into();
        self.root["public_url_aliases"] = json!([format!("http://{literal}:{port}")]);
    }

    /// For a tunnel program on this machine, which connects over loopback and names the client in `X-Forwarded-For`.
    /// The configuration's own `trusted_proxies` stays, even when it is empty.
    pub fn trust_tunnel(&mut self) {
        if self.root.get("trusted_proxies").is_none() {
            self.root["trusted_proxies"] = json!(["127.0.0.1/32", "::1/128"]);
        }
    }

    /// Port of `up` and of the default URL of client commands.
    pub fn port(&self) -> Result<u16> {
        self.port_from(&["PORT", "CRABWIRE_PORT"], 8870)
    }
    /// Port from the first of these variables that is set.
    pub fn port_from(&self, names: &[&str], default: u16) -> Result<u16> {
        let Some((name, text)) = names.iter().find_map(|n| Some((n, self.env(n)?.trim()))) else { return Ok(default) };
        let port = text.parse().ok().filter(|p| *p > 0);
        port.ok_or_else(|| error(format!("{name} must be a port number from 1 to 65535.")))
    }
    /// Bind address from the environment.
    pub fn host(&self) -> String {
        self.env("CRABWIRE_HOST").or(self.env("CRABWIRE_DEFAULT_HOST")).unwrap_or("127.0.0.1").trim().to_string()
    }

    /// The instance time zone.
    pub fn timezone(&self) -> chrono_tz::Tz {
        self.str("timezone").and_then(|z| z.parse().ok()).unwrap_or(chrono_tz::UTC)
    }
    /// Calendar day (`YYYY-MM-DD`) of a Unix time in the instance time zone.
    pub fn day(&self, at: f64) -> String {
        let at = chrono::DateTime::from_timestamp(at as i64, 0).unwrap_or_default();
        at.with_timezone(&self.timezone()).format("%Y-%m-%d").to_string()
    }

    /// Static keys that may only read one inbox: key name to agent.
    pub fn inbox_keys(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::from([("channel".to_string(), "claude-code".to_string())]);
        for (key, agent) in self.get("auth.inbox_keys").and_then(Value::as_object).into_iter().flatten() {
            out.extend(agent.as_str().map(|a| (key.clone(), a.to_string())));
        }
        out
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
    /// Static bearer keys by agent name (`CRABWIRE_KEY_CLAUDE_CODE` is `claude-code`).
    pub fn static_keys(&self) -> BTreeMap<String, String> {
        self.env
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix("CRABWIRE_KEY_")?.to_lowercase().replace('_', "-"), v.trim())))
            .filter(|(name, key)| !name.is_empty() && !key.is_empty())
            .map(|(name, key)| (name, key.to_string()))
            .collect()
    }
    /// Enabled blocks: the defaults `mcp` and `webhook` first unless replaced, then config order.
    pub fn blocks(&self) -> Vec<BlockCfg> {
        let empty = Map::new();
        let map = self.get("blocks").and_then(Value::as_object).unwrap_or(&empty);
        let kind_of = |name: &str, raw: &Value| raw.get("use").and_then(Value::as_str).unwrap_or(name).to_string();
        let defaults = ["mcp", "webhook"];
        let replaced = |kind: &str| map.iter().any(|(n, b)| n != kind && kind_of(n, b) == kind);
        let empty_block = json!({});
        let own = defaults.iter().filter(|k| map.contains_key(**k) || !replaced(k));
        own.map(|k| (*k, map.get(*k).unwrap_or(&empty_block)))
            .chain(map.iter().map(|(n, b)| (n.as_str(), b)).filter(|(n, _)| !defaults.contains(n)))
            .filter(|(_, raw)| raw.get("enabled").and_then(Value::as_bool) != Some(false))
            .map(|(name, raw)| BlockCfg { name: name.into(), kind: kind_of(name, raw), raw: raw.clone() })
            .collect()
    }

    /// Merges the settings saved at run time under those of the file and the environment.
    pub fn with_stored_blocks(mut self, store: &Store) -> Result<Self> {
        self.stored = stored_blocks(store)?;
        for (name, text) in &self.stored {
            let mut merged: Value = serde_json::from_str(text)?;
            match self.root.get("blocks").and_then(|b| b.get(name)) {
                Some(own) => tree::merge(&mut merged, own.clone()),
                None => self.stored_only.push(name.clone()),
            }
            if let Err(e) = check::block(name, &mut merged) {
                self.problems.push(format!("Saved settings are not used: {}", e.message));
                continue;
            }
            if !self.root.get("blocks").is_some_and(Value::is_object) {
                self.root["blocks"] = json!({});
            }
            self.root["blocks"][name] = merged;
        }
        Ok(self)
    }
}

/// The directory that holds `config/crabwire.yaml`, or the file's own directory when it is not in one named `config`.
fn instance_of(file: &Path) -> Option<PathBuf> {
    let parent = file.parent()?;
    Some(if parent.ends_with("config") { parent.parent()? } else { parent }.to_path_buf())
}

/// Test configuration: keys for `owner`, `claude` and `codex`, a public URL, no files.
#[doc(hidden)]
pub fn test_config(mut root: Value) -> Config {
    if root.get("public_url").is_none() {
        root["public_url"] = json!("https://crabwire.example.com");
    }
    let env = ["owner", "claude", "codex"]
        .map(|n| (format!("CRABWIRE_KEY_{}", n.to_uppercase()), format!("{n}-key-0123456789-0123456789")));
    Config::from_value(root, env.into())
}

/// Saves settings for a block chosen at run time (console, `connect`). They are merged under the file on the next
/// load, so the file wins. Emits `Event::Reload`.
///
/// `settings` is a JSON merge patch on what was saved before: maps merge, null removes a key.
pub fn save_block(app: &crate::app::SharedApp, name: &str, settings: Value) -> Result<()> {
    let changed = app.store.kv_update(STORED, name, |before| {
        let mut saved: Value = before.map(serde_json::from_str).transpose()?.unwrap_or_else(|| json!({}));
        patch(&mut saved, settings);
        check::block(name, &mut saved)?;
        Ok(saved.to_string())
    })?;
    if changed {
        app.bus.emit(crate::bus::Event::Reload);
    }
    Ok(())
}

/// The settings `save_block` keeps for each block, as stored.
pub fn stored_blocks(store: &Store) -> Result<Vec<(String, String)>> {
    store.kv_list(STORED)
}

fn patch(base: &mut Value, change: Value) {
    let Value::Object(change) = change else {
        *base = change;
        return;
    };
    if !base.is_object() {
        *base = json!({});
    }
    for (key, value) in change {
        if value.is_null() {
            base.as_object_mut().map(|b| b.shift_remove(&key));
        } else {
            patch(&mut base[&key], value);
        }
    }
}

#[cfg(test)]
mod tests;
