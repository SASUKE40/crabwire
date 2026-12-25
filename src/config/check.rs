//! Rules for every configuration key. Checks the merged tree and brings it to one shape: lists are lists, agent
//! names are normalised, `off` is a string. Messages name the key and the rule, never the value.

use super::{
    BLOCK_KINDS, Config, address,
    env::{self, Env},
    error,
};
use crate::{Error, Result, core::agents};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, sync::LazyLock};

const MAX: u64 = i64::MAX as u64;

/// Whole numbers with their range.
const NUMBERS: &[(&str, u64, u64)] = &[
    ("turn_cap", 0, MAX),
    ("stuck_handle_s", 1, MAX),
    ("trust.third_party_window_seconds", 1, MAX),
    ("delivery_log.body_seconds", 0, MAX),
    ("delivery_log.hash_seconds", 1, MAX),
    ("backup.keep", 1, MAX),
    ("backup.max_age_days", 0, MAX),
    ("memory.backup.debounce_s", 0, 86_400),
    ("memory.backup.max_delay_s", 0, 86_400),
    ("modes.assist_max_chars", 1, MAX),
    ("modes.digest_minutes", 1, MAX),
    ("auth.access_token_ttl", 1, MAX),
    ("auth.refresh_token_ttl", 1, MAX),
    ("audit.retention_days", 1, MAX),
];
const FLAGS: &[&str] = &["auth.agent_owner_access", "updates.automatic", "memory.mirror", "memory.sync"];
const TEXTS: &[&str] =
    &["data_dir", "branding.display_name", "branding.icon", "branding.logo_assets_dir", "memory.mirror_dir"];
const MAPS: &[&str] = &[
    "branding",
    "fire_caps",
    "delivery_log",
    "trust",
    "backup",
    "updates",
    "memory",
    "memory.backup",
    "audit",
    "auth",
    "blocks",
    "agents",
    "targets",
    "targets.aliases",
    "visibility",
    "visibility.defaults",
    "visibility.resources",
    "modes",
    "modes.projects",
];
const LOCALES: &[&str] = &["en", "zh-Hans", "zh-Hant", "es", "fr", "de", "ko", "ja"];
const MODES: &[&str] = &["off", "watch", "assist", "triage", "work"];
const ACTIONS: &[&str] = &["reply", "label", "comment", "open_issue", "link_duplicate", "notify_owner"];
/// <https://www.cloudflare.com/ips/>
const CLOUDFLARE: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

macro_rules! pattern {
    ($name:ident, $re:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($re).unwrap());
    };
}
pattern!(COLOR, r"^#[0-9A-Fa-f]{6}$");
pattern!(CHANNEL, r"^\d+\.\d+$");
pattern!(PROJECT, r"^[a-z0-9][a-z0-9-]{0,47}$");
pattern!(AGENT, r"^[a-z0-9][a-z0-9-]{0,39}$");
pattern!(BLOCK, r"^[a-z0-9][a-z0-9_-]{0,39}$");
pattern!(TOOL, r"^[a-z0-9_]+$");
pattern!(TARGET, r"^[A-Za-z0-9][A-Za-z0-9:_./@#+-]{0,199}$");
pattern!(LINK_KEY, r"^[a-z][a-z0-9]*(?:_[a-z0-9]+)*_project$");
pattern!(RESOURCE, r"^(?:target|channel|memory|route|tool):\S+$");
pattern!(SENDER, r"^(?:[UWB][A-Z0-9]{2,}|workspace:\S+|[a-z][a-z0-9_-]*:-?\d{1,24})$");
pattern!(HOST, r"^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*$");
pattern!(SETUP_CODE, r"^[0-9a-f]{64}$");

fn bad(key: &str, rule: &str) -> Error {
    error(format!("{key} {rule}"))
}

/// Everything that does not depend on the final public address.
pub fn run(cfg: &mut Config) -> Result<()> {
    keys(&cfg.env)?;
    let root = &mut cfg.root;
    for path in MAPS {
        map(root, path)?;
    }
    numbers(root)?;
    texts(root)?;
    proxies(root, &cfg.env)?;
    caps(root)?;
    updates(root)?;
    auth(root, &cfg.env)?;
    blocks(root, &mut cfg.problems)?;
    registry(root)?;
    routing(root)?;
    visibility(root)?;
    modes(root)
}

/// Checks that need the final public address; `cfg.public_url` is already in normal form.
pub fn addresses(cfg: &Config) -> Result<()> {
    let primary = cfg.public_url();
    let aliases = cfg.strings("public_url_aliases").unwrap_or_default();
    if primary.is_none() && !aliases.is_empty() {
        return Err(bad("public_url_aliases", "needs a public_url."));
    }
    if cfg.str("public_url").is_some_and(|p| aliases.iter().any(|a| a == p)) {
        return Err(bad("public_url_aliases", "must not repeat public_url."));
    }
    if let Some(rp) = cfg.str("auth.passkey_rp_id") {
        // The way in from the host of a container is no public address, unless there is no other.
        let local = address::compose_origin(&cfg.env)?.filter(|url| primary.as_ref() != Some(url));
        let covered = |url: &String| {
            address::host_of(url).is_some_and(|h| h == rp || h.strip_suffix(rp).is_some_and(|rest| rest.ends_with('.')))
        };
        if !cfg.public_urls().iter().filter(|url| local.as_ref() != Some(url)).all(covered) {
            return Err(bad(
                "auth.passkey_rp_id",
                "must equal, or be a parent domain of, the host of every public URL.",
            ));
        }
    }
    if cfg.get("auth.oidc").is_some() && primary.is_none() {
        return Err(bad("auth.oidc", "needs a public_url."));
    }
    Ok(())
}

fn keys(env: &Env) -> Result<()> {
    for (name, value) in env.iter().filter(|(k, _)| k.starts_with("CRABWIRE_KEY_") && k.len() > 8) {
        let len = value.trim().chars().count();
        if len > 0 && len < 24 {
            return Err(bad(name, "must have at least 24 characters."));
        }
    }
    if let Some(code) = env.get("CRABWIRE_SETUP_CODE") {
        let base64 = code.len() == 44 && crate::util::b64_decode(code).is_some_and(|b| b.len() == 32);
        if !SETUP_CODE.is_match(code) && !base64 {
            return Err(bad("CRABWIRE_SETUP_CODE", "must be 64 lowercase hex digits, or 32 bytes in standard Base64."));
        }
    }
    Ok(())
}

// --- access to the tree

fn at<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |v, key| v.get(key))
}

/// The value at a path unless absent or null.
fn some<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    at(root, path).filter(|v| !v.is_null())
}

fn put(root: &mut Value, path: &str, value: Value) {
    let mut slot = root;
    for key in path.split('.') {
        if !slot.is_object() {
            *slot = json!({});
        }
        slot = &mut slot[key];
    }
    *slot = value;
}

fn map<'a>(root: &'a Value, path: &str) -> Result<Option<&'a Map<String, Value>>> {
    some(root, path).map(|v| v.as_object().ok_or_else(|| bad(path, "must be a mapping."))).transpose()
}

fn number(root: &Value, path: &str, low: u64, high: u64) -> Result<Option<u64>> {
    let Some(value) = some(root, path) else { return Ok(None) };
    let rule = match (low, high) {
        (0, MAX) => "must be a whole number, 0 or more.".to_string(),
        (1, MAX) => "must be a whole number above 0.".to_string(),
        _ => format!("must be a whole number from {low} to {high}."),
    };
    let found = value.as_u64().filter(|n| (low..=high).contains(n));
    found.map(Some).ok_or_else(|| bad(path, &rule))
}

fn flag(root: &Value, path: &str) -> Result<()> {
    match some(root, path) {
        Some(v) if !v.is_boolean() => Err(bad(path, "must be true or false.")),
        _ => Ok(()),
    }
}

fn text<'a>(root: &'a Value, path: &str) -> Result<Option<&'a str>> {
    let Some(value) = some(root, path) else { return Ok(None) };
    let found = value.as_str().map(str::trim).filter(|s| !s.is_empty());
    found.map(Some).ok_or_else(|| bad(path, "must be text that is not empty."))
}

/// A list of texts; a single text counts as a list of one.
fn list(value: &Value, path: &str) -> Result<Vec<String>> {
    let items = match value {
        Value::String(_) => std::slice::from_ref(value),
        Value::Array(items) => items,
        _ => return Err(bad(path, "must be a list of texts.")),
    };
    items
        .iter()
        .map(|v| v.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .collect::<Option<_>>()
        .ok_or_else(|| bad(path, "must be a list of texts that are not empty."))
}

/// Replaces the list at a path by its checked form.
fn texts_at(root: &mut Value, path: &str, rule: &str, ok: impl Fn(&str) -> bool) -> Result<Option<Vec<String>>> {
    let Some(value) = some(root, path) else { return Ok(None) };
    let items = list(value, path)?;
    if !items.iter().all(|s| ok(s)) {
        return Err(bad(path, rule));
    }
    put(root, path, json!(items));
    Ok(Some(items))
}

fn agent(name: &str, path: &str) -> Result<String> {
    let name = name.trim().to_lowercase().replace('_', "-");
    if AGENT.is_match(&name) { Ok(name) } else { Err(bad(path, "holds a name that is not a valid agent name.")) }
}

fn comma(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

// --- core keys

fn numbers(root: &mut Value) -> Result<()> {
    // Null switches the cap off, which every reader sees as 0.
    if at(root, "turn_cap").is_some_and(Value::is_null) {
        put(root, "turn_cap", 0.into());
    }
    for (path, low, high) in NUMBERS {
        number(root, path, *low, *high)?;
    }
    let get = |path, default| some(root, path).and_then(Value::as_u64).unwrap_or(default);
    if get("delivery_log.body_seconds", 3600) > get("delivery_log.hash_seconds", 604_800) {
        return Err(bad("delivery_log.body_seconds", "must not be larger than delivery_log.hash_seconds."));
    }
    match some(root, "memory.mirror_debounce_s") {
        Some(v) if !v.as_f64().is_some_and(|n| (0.0..=86_400.0).contains(&n)) => {
            Err(bad("memory.mirror_debounce_s", "must be a number from 0 to 86400."))
        }
        _ => Ok(()),
    }
}

fn texts(root: &Value) -> Result<()> {
    for path in FLAGS {
        flag(root, path)?;
    }
    for path in TEXTS {
        text(root, path)?;
    }
    if text(root, "branding.accent_color")?.is_some_and(|c| !COLOR.is_match(c)) {
        return Err(bad("branding.accent_color", "must be a color such as \"#64748b\"."));
    }
    if text(root, "locale")?.is_some_and(|l| !LOCALES.contains(&l)) {
        return Err(bad("locale", &format!("must be one of {}.", LOCALES.join(", "))));
    }
    if text(root, "timezone")?.is_some_and(|z| z.parse::<chrono_tz::Tz>().is_err()) {
        return Err(bad("timezone", "must be a time zone name such as Europe/Berlin."));
    }
    Ok(())
}

fn proxies(root: &mut Value, env: &Env) -> Result<()> {
    let items = match (root.get("trusted_proxies"), env::get(env, "CRABWIRE_TRUSTED_PROXIES")) {
        (Some(Value::Null), _) | (None, None) => return Ok(()),
        (Some(value), _) => list(value, "trusted_proxies")?,
        (None, Some(text)) => comma(text),
    };
    let mut out = BTreeSet::new();
    for item in items {
        if item.eq_ignore_ascii_case("cloudflare") {
            out.extend(CLOUDFLARE.iter().map(|s| s.to_string()));
            continue;
        }
        let net = item.parse::<ipnet::IpNet>().or_else(|_| item.parse::<std::net::IpAddr>().map(Into::into));
        let net =
            net.map_err(|_| bad("trusted_proxies", "must list address ranges such as 10.0.0.0/8, or cloudflare."));
        out.insert(net?.trunc().to_string());
    }
    root["trusted_proxies"] = json!(out);
    Ok(())
}

fn caps(root: &Value) -> Result<()> {
    let Some(caps) = map(root, "fire_caps")? else { return Ok(()) };
    let limits = |entry: &Value, path: &str| -> Result<()> {
        let full = |key: &str| format!("{path}.{key}");
        let prefixed = |e: Error, key: &str| error(e.message.replacen(key, &full(key), 1));
        let entry_map = entry.as_object().ok_or_else(|| bad(path, "must be a mapping."))?;
        if entry_map.get("burst").is_some_and(|b| !b.is_null() && !b.is_object()) {
            return Err(bad(&full("burst"), "must be null or {count, window_seconds}."));
        }
        number(entry, "burst.count", 1, MAX).map_err(|e| prefixed(e, "burst.count"))?;
        number(entry, "burst.window_seconds", 1, 86_400).map_err(|e| prefixed(e, "burst.window_seconds"))?;
        number(entry, "daily", 1, MAX).map_err(|e| prefixed(e, "daily"))?;
        Ok(())
    };
    limits(&root["fire_caps"], "fire_caps")?;
    let routines = caps.get("routines").filter(|r| !r.is_null());
    let routines = routines.map(|r| r.as_object().ok_or_else(|| bad("fire_caps.routines", "must be a mapping.")));
    for (name, entry) in routines.transpose()?.into_iter().flatten() {
        limits(entry, &format!("fire_caps.routines.{name}"))?;
    }
    Ok(())
}

fn updates(root: &Value) -> Result<()> {
    let Some(updates) = map(root, "updates")? else { return Ok(()) };
    if let Some(key) = updates.keys().find(|k| !["automatic", "channel", "owner_project"].contains(&k.as_str())) {
        return Err(bad(&format!("updates.{key}"), "is not a known key."));
    }
    match updates.get("channel") {
        None | Some(Value::Null) => {}
        Some(Value::String(c)) if c == "stable" || CHANNEL.is_match(c) => {}
        Some(_) => return Err(bad("updates.channel", "must be stable or a quoted version such as \"1.4\".")),
    }
    if text(root, "updates.owner_project")?.is_some_and(|p| !PROJECT.is_match(p) || p == "general") {
        return Err(bad("updates.owner_project", "must be a project slug."));
    }
    Ok(())
}

// --- auth

fn auth(root: &mut Value, env: &Env) -> Result<()> {
    if some(root, "auth").is_none() {
        root["auth"] = json!({});
    }
    let emails = match (at(root, "auth.owner_emails"), env::get(env, "CRABWIRE_OWNER_EMAILS")) {
        (None, Some(text)) => comma(text),
        (Some(value), _) if !value.is_null() => list(value, "auth.owner_emails")?,
        _ => vec![],
    };
    if emails.iter().any(|e| !e.contains('@')) {
        return Err(bad("auth.owner_emails", "must list email addresses."));
    }
    if !emails.is_empty() {
        root["auth"]["owner_emails"] = emails.iter().map(|e| e.to_lowercase()).collect();
    }
    owner_agents(root)?;
    access(root, env, emails.is_empty())?;
    oidc(root, env, emails.is_empty())?;
    texts_at(root, "auth.redirect_uris", "must list URIs, each exact or ending in /*.", |s| s.contains(':'))?;
    if let Some(hosts) =
        texts_at(root, "auth.cimd_hosts", "must list host names.", |h| HOST.is_match(&h.to_lowercase()))?
    {
        root["auth"]["cimd_hosts"] = hosts.iter().map(|h| h.to_lowercase()).collect();
    }
    if let Some(rp) = text(root, "auth.passkey_rp_id")? {
        let rp = rp.to_lowercase();
        if !rp.contains('.') || !HOST.is_match(&rp) {
            return Err(bad("auth.passkey_rp_id", "must be a domain that contains a dot."));
        }
        root["auth"]["passkey_rp_id"] = rp.into();
    }
    source_names(root)?;
    limits(root)?;
    inbox_keys(root)
}

fn owner_agents(root: &mut Value) -> Result<()> {
    let mut seen: Vec<Vec<String>> = vec![];
    for path in ["auth.owner_agents", "auth.scoped_agents"] {
        let Some(value) = some(root, path) else { continue };
        let names = list(value, path)?.iter().map(|n| agent(n, path)).collect::<Result<Vec<_>>>()?;
        put(root, path, json!(names));
        seen.push(names);
    }
    if let [owners, scoped] = &seen[..]
        && let Some(name) = owners.iter().find(|n| scoped.contains(n))
    {
        return Err(error(format!("The agent {name} is in both auth.owner_agents and auth.scoped_agents; keep one.")));
    }
    Ok(())
}

fn access(root: &mut Value, env: &Env, no_emails: bool) -> Result<()> {
    const PATH: &str = "auth.cloudflare_access";
    if at(root, PATH).is_none() {
        let part = |name| env::get(env, name).map_or(Value::Null, Value::from);
        let (team, aud) = (part("CLOUDFLARE_ACCESS_TEAM_DOMAIN"), part("CLOUDFLARE_ACCESS_AUD"));
        if team.is_null() && aud.is_null() {
            return Ok(());
        }
        put(root, PATH, json!({"team_domain": team, "aud": aud}));
    }
    if map(root, PATH)?.is_none() {
        return Ok(());
    }
    let (Some(team), Some(_)) =
        (text(root, "auth.cloudflare_access.team_domain")?, text(root, "auth.cloudflare_access.aud")?)
    else {
        return Err(bad(PATH, "needs both team_domain and aud."));
    };
    let team = team.to_lowercase();
    let team = team.trim_start_matches("https://").trim_end_matches('/');
    if !team.contains('.') || !HOST.is_match(team) {
        return Err(bad("auth.cloudflare_access.team_domain", "must be a host such as team.cloudflareaccess.com."));
    }
    if no_emails {
        return Err(bad(PATH, "needs auth.owner_emails."));
    }
    root["auth"]["cloudflare_access"]["team_domain"] = team.into();
    Ok(())
}

fn oidc(root: &mut Value, env: &Env, no_emails: bool) -> Result<()> {
    if map(root, "auth.oidc")?.is_none() {
        return Ok(());
    }
    for key in ["issuer", "client_id", "client_secret_env"] {
        if text(root, &format!("auth.oidc.{key}"))?.is_none() {
            return Err(bad(&format!("auth.oidc.{key}"), "is required."));
        }
    }
    text(root, "auth.oidc.name")?;
    if !text(root, "auth.oidc.issuer")?.is_some_and(|i| url::Url::parse(i).is_ok_and(|u| u.scheme() == "https")) {
        return Err(bad("auth.oidc.issuer", "must be an https URL."));
    }
    if text(root, "auth.oidc.client_secret_env")?.is_none_or(|name| env::get(env, name).is_none()) {
        return Err(bad("auth.oidc.client_secret_env", "names an environment variable that is not set."));
    }
    let subjects = texts_at(root, "auth.oidc.owner_subjects", "", |_| true)?.unwrap_or_default();
    if subjects.is_empty() && no_emails {
        return Err(bad("auth.oidc", "needs owner_subjects or auth.owner_emails."));
    }
    Ok(())
}

fn source_names(root: &mut Value) -> Result<()> {
    const PATH: &str = "auth.source_names";
    let Some(names) = map(root, PATH)? else { return Ok(()) };
    let mut out = Map::new();
    for (domain, name) in names {
        let domain = domain.trim().trim_start_matches('.').to_lowercase();
        if !HOST.is_match(&domain) && !address::is_loopback(&domain) {
            return Err(bad(PATH, "must map domains to agent names."));
        }
        let name = name.as_str().ok_or_else(|| bad(PATH, "must map domains to agent names."))?;
        out.insert(domain, agent(name, PATH)?.into());
    }
    put(root, PATH, out.into());
    Ok(())
}

fn limits(root: &mut Value) -> Result<()> {
    let scope = |s: &str| match s.split_once(':') {
        None => s == "*" || s == "general",
        Some(("agent", name)) => AGENT.is_match(name),
        Some(("project", slug)) => PROJECT.is_match(slug),
        _ => false,
    };
    type Rule<'a> = (&'a str, &'a str, &'a dyn Fn(&str) -> bool);
    let rules: [Rule; 3] = [
        ("auth.key_scopes", "must list *, general, agent:<name> or project:<slug>.", &scope),
        ("auth.key_tools", "must list tool names.", &|s| TOOL.is_match(s)),
        ("auth.key_targets", "must list target addresses or slugs.", &|s| TARGET.is_match(s)),
    ];
    for (path, rule, ok) in rules {
        let Some(entries) = map(root, path)? else { continue };
        let mut out = Map::new();
        for (name, value) in entries.iter().filter(|(_, v)| !v.is_null()) {
            let items = list(value, &format!("{path}.{name}"))?;
            if !items.iter().all(|s| ok(s)) {
                return Err(bad(&format!("{path}.{name}"), rule));
            }
            if out.insert(agent(name, path)?, json!(items)).is_some() {
                return Err(bad(path, "names one agent twice."));
            }
        }
        put(root, path, out.into());
    }
    Ok(())
}

fn inbox_keys(root: &mut Value) -> Result<()> {
    const PATH: &str = "auth.inbox_keys";
    let mut out = Map::new();
    out.insert("channel".into(), "claude-code".into());
    for (key, name) in map(root, PATH)?.into_iter().flatten() {
        let name = name.as_str().ok_or_else(|| bad(PATH, "must map key names to agent names."))?;
        out.insert(agent(key, PATH)?, agent(name, PATH)?.into());
    }
    put(root, PATH, out.into());
    Ok(())
}

// --- blocks and agents

fn blocks(root: &mut Value, problems: &mut Vec<String>) -> Result<()> {
    let Some(Value::Object(blocks)) = root.get_mut("blocks") else { return Ok(()) };
    let mut retired = vec![];
    for (name, settings) in blocks.iter_mut() {
        if settings.is_null() {
            *settings = json!({});
        }
        block(name, settings)?;
        if settings.get("use").and_then(Value::as_str).unwrap_or(name) == "muse" {
            retired.push(name.clone());
        }
    }
    for name in retired {
        blocks.remove(&name);
        problems.push(format!("blocks.{name} has the retired type muse. Remove it from the configuration."));
    }
    Ok(())
}

/// Rules shared by every block type; also used for settings saved at run time.
pub fn block(name: &str, settings: &mut Value) -> Result<()> {
    let path = format!("blocks.{name}");
    if !BLOCK.is_match(name) {
        return Err(bad(&path, "must have a name of lowercase letters, digits, - and _ (at most 40)."));
    }
    let Some(entries) = settings.as_object_mut() else { return Err(bad(&path, "must be a mapping.")) };
    let kind = match entries.get("use") {
        None | Some(Value::Null) => name,
        Some(kind) => kind.as_str().ok_or_else(|| bad(&format!("{path}.use"), "must be a block type."))?,
    };
    if kind != "muse" && !BLOCK_KINDS.contains(&kind) {
        return Err(bad(&path, &format!("has an unknown type. Known types: {}.", BLOCK_KINDS.join(", "))));
    }
    if entries.get("enabled").is_some_and(|v| !v.is_boolean() && !v.is_null()) {
        return Err(bad(&format!("{path}.enabled"), "must be true or false."));
    }
    number(settings, "daily_cap", 1, MAX)
        .map_err(|_| bad(&format!("{path}.daily_cap"), "must be a whole number above 0."))?;
    name_off(settings);
    Ok(())
}

/// YAML 1.1 habits turn a bare `off` into false; modes are always texts here.
fn name_off(value: &mut Value) {
    let off = |v: &mut Value| {
        if *v == Value::Bool(false) {
            *v = "off".into();
        }
    };
    let Value::Object(entries) = value else { return };
    for (key, child) in entries {
        match (key.as_str(), child) {
            ("mode" | "dm_mode", child) => off(child),
            ("channels", Value::Object(channels)) => channels.values_mut().for_each(|channel| {
                off(channel);
                name_off(channel);
            }),
            (_, child) => name_off(child),
        }
    }
}

fn registry(root: &Value) -> Result<()> {
    for (name, entry) in map(root, "agents")?.into_iter().flatten().filter(|(_, v)| !v.is_null()) {
        let path = format!("agents.{name}");
        if !agents::valid_name(name) {
            return Err(bad(&path, "is not a valid agent name."));
        }
        let full = |key: &str| format!("{path}.{key}");
        let under = |e: Error, key: &str| error(e.message.replacen(key, &full(key), 1));
        if !entry.is_object() {
            return Err(bad(&path, "must be a mapping."));
        }
        for key in ["preset", "label", "from_block", "link_key"] {
            text(entry, key).map_err(|e| under(e, key))?;
        }
        if text(entry, "preset")?.is_some_and(|p| !agents::is_preset(p)) {
            return Err(bad(&full("preset"), "is not a known preset."));
        }
        if text(entry, "link_key")?.is_some_and(|k| !LINK_KEY.is_match(k)) {
            return Err(bad(&full("link_key"), "must look like example_project."));
        }
        map(entry, "match").map_err(|e| under(e, "match"))?;
        for key in ["redirect_uris", "redirect_hosts", "cimd_hosts", "cimd_patterns"] {
            let path = full(&format!("match.{key}"));
            let Some(value) = some(&entry["match"], key) else { continue };
            let items = list(value, &path)?;
            if key == "cimd_patterns" && items.iter().any(|p| agents::full_match(p).is_none()) {
                return Err(bad(&path, "holds an invalid regular expression."));
            }
        }
    }
    Ok(())
}

// --- routing, visibility and modes

fn routing(root: &mut Value) -> Result<()> {
    texts_at(root, "targets.priority", "must list blocks or addresses.", |s| !s.contains(char::is_whitespace))?;
    for (alias, target) in map(root, "targets.aliases")?.into_iter().flatten() {
        if !AGENT.is_match(alias) || !target.as_str().is_some_and(|t| TARGET.is_match(t)) {
            return Err(bad(&format!("targets.aliases.{alias}"), "must map a slug to an address."));
        }
    }
    let Some(routes) = some(root, "routes") else { return Ok(()) };
    let routes = routes.as_array().ok_or_else(|| bad("routes", "must be a list."))?;
    for (n, route) in routes.iter().enumerate() {
        let full = |key: &str| format!("routes[{n}].{key}");
        if !route.get("to").and_then(Value::as_str).is_some_and(|t| TARGET.is_match(t.trim())) {
            return Err(bad(&full("to"), "must be a target address."));
        }
        let rule = route.get("match").filter(|m| !m.is_null());
        if rule.is_some_and(|m| !m.is_object()) {
            return Err(bad(&full("match"), "must be a mapping with agent and project."));
        }
        let field = |key: &str| rule.and_then(|m| m.get(key)).filter(|v| !v.is_null());
        for (key, ok) in [("agent", &*AGENT), ("project", &*PROJECT)] {
            if field(key).is_some_and(|v| !v.as_str().is_some_and(|s| ok.is_match(s))) {
                return Err(bad(&full(&format!("match.{key}")), &format!("must be a valid {key} name.")));
            }
        }
        if route.get("defaults").is_some_and(|d| !d.is_null() && !d.is_object()) {
            return Err(bad(&full("defaults"), "must be a mapping."));
        }
        flag(route, "allow_override").map_err(|_| bad(&full("allow_override"), "must be true or false."))?;
    }
    Ok(())
}

fn visibility(root: &mut Value) -> Result<()> {
    let rule = "must be private, shared, or a list of people such as U0123, workspace:acme or telegram:42.";
    for section in ["visibility.defaults", "visibility.resources"] {
        let Some(entries) = map(root, section)? else { continue };
        let mut out = Map::new();
        for (key, value) in entries {
            let path = format!("{section}.{key}");
            let known = match section {
                "visibility.defaults" => ["target", "channel", "memory", "route", "tool"].contains(&key.as_str()),
                _ => RESOURCE.is_match(key),
            };
            if !known {
                return Err(bad(&path, "must name a target, channel, memory, route or tool."));
            }
            let value = match value.as_str() {
                Some(word @ ("private" | "shared")) => word.into(),
                _ => {
                    let people = list(value, &path).map_err(|_| bad(&path, rule))?;
                    if people.is_empty() || !people.iter().all(|p| SENDER.is_match(p)) {
                        return Err(bad(&path, rule));
                    }
                    json!(people)
                }
            };
            out.insert(key.clone(), value);
        }
        put(root, section, out.into());
    }
    crate::core::visibility::check_config(root).map_err(|e| error(e.message))
}

fn modes(root: &mut Value) -> Result<()> {
    let Some(modes) = root.get_mut("modes").filter(|m| m.is_object()) else { return Ok(()) };
    let off = |v: &mut Value| {
        if *v == Value::Bool(false) {
            *v = "off".into();
        }
    };
    if let Some(default) = modes.get_mut("default") {
        off(default);
        if !default.is_null() && !is_mode(default) {
            return Err(bad("modes.default", &format!("must be one of {}.", MODES.join(", "))));
        }
    }
    let Some(Value::Object(projects)) = modes.get_mut("projects") else { return Ok(()) };
    for (slug, entry) in projects {
        let path = format!("modes.projects.{slug}");
        if !PROJECT.is_match(slug) {
            return Err(bad(&path, "must be a project slug."));
        }
        off(entry);
        name_off(entry);
        if entry.is_object() {
            mode_entry(entry, &path)?;
        } else if !is_mode(entry) {
            return Err(bad(&path, &format!("must be one of {}, or a mapping with mode.", MODES.join(", "))));
        }
    }
    Ok(())
}

fn is_mode(value: &Value) -> bool {
    value.as_str().is_some_and(|m| MODES.contains(&m))
}

fn mode_entry(entry: &mut Value, path: &str) -> Result<()> {
    if !entry.get("mode").is_some_and(is_mode) {
        return Err(bad(&format!("{path}.mode"), &format!("must be one of {}.", MODES.join(", "))));
    }
    if let Some(actions) = some(entry, "actions") {
        let path = format!("{path}.actions");
        let actions = list(actions, &path)?;
        if !actions.iter().all(|a| ACTIONS.contains(&a.as_str())) {
            return Err(bad(&path, &format!("must list any of {}.", ACTIONS.join(", "))));
        }
        entry["actions"] = json!(actions);
    }
    for key in ["project", "target"] {
        text(entry, key).map_err(|_| bad(&format!("{path}.{key}"), "must be text that is not empty."))?;
    }
    Ok(())
}
