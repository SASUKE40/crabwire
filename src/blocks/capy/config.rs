//! Settings, target texts and keys.

use crate::{Error, Result, app::SharedApp, config::BlockCfg, core::claims, util};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{sync::LazyLock, time::Duration};
use url::Url;

pub(super) const READ_KEY: &str = "CAPY_API_KEY";
pub(super) const AGENT_KEY: &str = "CAPY_API_KEY_AS_";
const SERVICE_KEY: &str = "CAPY_API_KEY_SERVICE";
const API: &str = "https://api.capy.ai/api/v1";
pub(super) const DELIVERIES: [&str; 3] = ["queue", "steer", "interrupt"];
pub(super) const KINDS: [&str; 3] = ["captain", "project", "thread"];

static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new("^capy_[A-Za-z0-9_-]{43}$").unwrap());
static ENV: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z_][A-Za-z0-9_]{0,127}$").unwrap());
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9_-]{1,100}$").unwrap());
static THREAD: LazyLock<Regex> = LazyLock::new(|| Regex::new("^jam_[A-Za-z0-9]{1,40}$").unwrap());
static PROJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new("^project_[A-Za-z0-9]{1,40}$").unwrap());
static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Z0-9]{2,10}-[0-9]{1,9}$").unwrap());

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Place {
    /// `captain`, `project` or `thread`.
    pub kind: String,
    /// As given: a Captain may still be a name.
    pub id: String,
}

impl Place {
    pub fn new(kind: &str, id: &str) -> Self {
        Self { kind: kind.into(), id: id.into() }
    }

    /// `[<block>:]<kind>:<id>`, a bare Capy id, or the name of a Captain.
    pub fn parse(block: &str, text: &str) -> Option<Self> {
        let text = text.trim();
        let own = text.strip_prefix(block).and_then(|rest| rest.strip_prefix(':')).unwrap_or(text).trim();
        if let Some((kind, id)) = own.split_once(':')
            && let Some(kind) = KINDS.iter().find(|k| k.eq_ignore_ascii_case(kind.trim()))
        {
            return Some(id.trim()).filter(|id| !id.is_empty()).map(|id| Self::new(kind, id));
        }
        match recognise(own) {
            Some((kind, id)) => Some(Self::new(&kind, &id)),
            None => (!own.is_empty()).then(|| Self::new("captain", own)),
        }
    }

    pub fn address(&self, block: &str) -> String {
        format!("{block}:{}:{}", self.kind, self.id)
    }
}

pub(super) fn recognise(text: &str) -> Option<(String, String)> {
    let kind = match text {
        t if THREAD.is_match(t) => "thread",
        t if PROJECT.is_match(t) => "project",
        _ => return None,
    };
    Some((kind.into(), text.into()))
}

/// A thread code as people see it in Capy, such as `ABC-123`.
pub(super) fn is_code(text: &str) -> bool {
    CODE.is_match(text)
}

/// An id that may stand in a request path.
pub(super) fn path_id(id: &str) -> Result<&str> {
    if ID.is_match(id) { Ok(id) } else { Err(Error::invalid("This is not a Capy id.")) }
}

pub(super) struct Settings {
    pub api_base: String,
    pub personal: bool,
    pub send_key_env: String,
    pub default_route: Option<(Place, Value)>,
    pub daily_cap: Option<u64>,
    pub captain_delivery: String,
    pub avatars: bool,
    pub ttl_s: f64,
    pub duplicate_window_s: f64,
    pub max_file_bytes: u64,
    pub key_check: Duration,
    pub reconnect_base_s: f64,
}

impl Settings {
    pub fn read(cfg: &BlockCfg) -> Result<Self> {
        let bad = |key: &str, what: &str| Error::invalid(format!("blocks.{}.{key} {what}", cfg.name));
        let number = |key: &str, default: f64| match cfg.get(key) {
            None => Ok(default),
            Some(v) => {
                v.as_f64().filter(|n| *n > 0.0 && *n <= 1e12).ok_or_else(|| bad(key, "must be a number above 0"))
            }
        };
        let one_of = |key: &str, default: &str, all: &[&str]| match cfg.get(key) {
            None => Ok(default.to_string()),
            Some(v) => match v.as_str().filter(|s| all.contains(s)) {
                Some(s) => Ok(s.to_string()),
                None => Err(bad(key, &format!("must be one of: {}", all.join(", ")))),
            },
        };
        let api_base = match cfg.get("api_base") {
            None => API.to_string(),
            Some(v) => {
                let base = v.as_str().and_then(|s| Url::parse(s.trim()).ok()).filter(is_base);
                let base = base.ok_or_else(|| bad("api_base", "must be an https address without a query"))?;
                base.as_str().trim_end_matches('/').to_string()
            }
        };
        let send_key_env = match cfg.get("send_key_env") {
            None => SERVICE_KEY.to_string(),
            // The value is not repeated: it may be a pasted key.
            Some(v) => v
                .as_str()
                .filter(|s| ENV.is_match(s) && !s.starts_with("capy_"))
                .ok_or_else(|| bad("send_key_env", "must be the name of an environment variable"))?
                .to_string(),
        };
        let avatars = match cfg.get("avatars") {
            None => true,
            Some(v) => v.as_bool().ok_or_else(|| bad("avatars", "must be true or false"))?,
        };
        Ok(Self {
            api_base,
            personal: one_of("identity", "service", &["service", "personal"])? == "personal",
            send_key_env,
            default_route: cfg.get("default_route").map(|v| default_route(cfg, v)).transpose()?,
            daily_cap: cfg.get("daily_cap").and_then(Value::as_u64),
            captain_delivery: one_of("captain_delivery", "queue", &DELIVERIES)?,
            avatars,
            ttl_s: number("handle_ttl_days", 7.0)? * 86_400.0,
            duplicate_window_s: number("duplicate_window_s", 600.0)?,
            max_file_bytes: number("max_file_bytes", 10_485_760.0)? as u64,
            key_check: Duration::from_secs_f64(number("key_check_interval_s", 1800.0)?),
            reconnect_base_s: number("reconnect_base_s", 1.0)?,
        })
    }
}

/// Keys travel with every request, so plain HTTP is only for this machine.
fn is_base(url: &Url) -> bool {
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.scheme() == "https" || (url.scheme() == "http" && local))
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// A target text, or an object with one target and route defaults.
fn default_route(cfg: &BlockCfg, value: &Value) -> Result<(Place, Value)> {
    let bad = |what: &str| Error::invalid(format!("blocks.{}.default_route {what}", cfg.name));
    if let Some(text) = value.as_str() {
        return Ok((Place::parse(&cfg.name, text).ok_or_else(|| bad("must name a target"))?, Value::Null));
    }
    let given = value.as_object().ok_or_else(|| bad("must be a target or a mapping"))?;
    let mut places = KINDS.iter().filter_map(|k| Some((k, given.get(*k).filter(|v| !v.is_null())?)));
    let (Some((kind, id)), None) = (places.next(), places.next()) else {
        return Err(bad("must have exactly one of captain, project and thread"));
    };
    let id = id.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| bad("must name its target"))?;
    let mut defaults = Map::new();
    for (key, v) in given.iter().filter(|(k, v)| !KINDS.contains(&k.as_str()) && !v.is_null()) {
        let fits = match key.as_str() {
            "model" => v.as_str().is_some_and(|s| !s.trim().is_empty()),
            "mode" => matches!(v.as_str(), Some("captain_thread" | "new_thread")),
            "delivery" => v.as_str().is_some_and(|s| DELIVERIES.contains(&s)),
            "repos" => v.as_array().is_some_and(|l| l.iter().all(Value::is_string)),
            _ => return Err(bad("may hold only a target, model, repos, mode and delivery")),
        };
        if !fits {
            return Err(bad(&format!("has an unusable {key}")));
        }
        defaults.insert(key.clone(), v.clone());
    }
    Ok((Place::new(kind, id), defaults.into()))
}

pub(super) fn schema() -> Value {
    json!({"type": "object", "properties": {
        "api_base": {"type": "string", "default": API},
        "identity": {"enum": ["service", "personal"], "default": "service"},
        "send_key_env": {"type": "string", "default": SERVICE_KEY},
        "default_route": {"type": ["string", "object"]},
        "daily_cap": {"type": "integer", "minimum": 1},
        "captain_delivery": {"enum": DELIVERIES, "default": "queue"},
        "avatars": {"type": "boolean", "default": true},
        "handle_ttl_days": {"type": "number", "default": 7},
        "duplicate_window_s": {"type": "number", "default": 600},
        "max_file_bytes": {"type": "integer", "default": 10_485_760},
        "key_check_interval_s": {"type": "number", "default": 1800},
        "reconnect_base_s": {"type": "number", "default": 1},
    }})
}

// ---- Keys ----

/// A key with the name it is stored under. Has no `Debug`, so it cannot end up in a log.
#[derive(Clone)]
pub(super) struct Key {
    pub env: String,
    pub value: String,
}

impl Key {
    pub fn find(app: &SharedApp, env: &str) -> Option<Self> {
        let value = claims::secret(app, env)?.trim().to_string();
        (!value.is_empty()).then(|| Self { env: env.into(), value })
    }
    /// Changes with the value and does not reveal it.
    pub fn version(&self) -> String {
        util::sha256_hex(format!("capy key {}", self.value))[..24].to_string()
    }
}

pub(super) fn valid_key(value: &str) -> bool {
    KEY.is_match(value.trim())
}

/// `CAPY_API_KEY_AS_<AGENT>`
pub(super) fn agent_env(agent: &str) -> String {
    let mut name = String::from(AGENT_KEY);
    for c in agent.to_uppercase().chars() {
        match c {
            'A'..='Z' | '0'..='9' => name.push(c),
            _ if !name.ends_with('_') || name.len() == AGENT_KEY.len() => name.push('_'),
            _ => {}
        }
    }
    name
}

impl Settings {
    pub fn read_key(&self, app: &SharedApp) -> Option<Key> {
        Key::find(app, READ_KEY)
    }

    /// Keys to try for a write, in order: the agent's own, the service key, and with `identity: personal` the read key.
    pub fn send_keys(&self, app: &SharedApp, agent: &str) -> Vec<Key> {
        let mut names = vec![agent_env(agent), self.send_key_env.clone()];
        names.extend(self.personal.then(|| READ_KEY.to_string()));
        let mut keys: Vec<Key> = vec![];
        for key in names.iter().filter_map(|n| Key::find(app, n)) {
            if !keys.iter().any(|k| k.value == key.value) {
                keys.push(key);
            }
        }
        keys
    }

    /// Every configured key: the read key, the shared send key and those of agents.
    pub fn all_keys(&self, app: &SharedApp) -> Vec<Key> {
        let mut names = vec![READ_KEY.to_string(), self.send_key_env.clone()];
        let stored = claims::stored_names(app).unwrap_or_default().into_iter().map(|(name, _)| name);
        let mut own: Vec<String> =
            app.cfg.env.keys().cloned().chain(stored).filter(|n| n.starts_with(AGENT_KEY)).collect();
        own.sort_unstable();
        names.extend(own);
        names.dedup();
        names.iter().filter_map(|n| Key::find(app, n)).collect()
    }
}
