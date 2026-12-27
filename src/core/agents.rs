//! Agent registry: presets, configured agents, agents that blocks bring, and agents known from credentials.

use crate::{
    Error, Result,
    app::SharedApp,
    config::address,
    core::{access, pairing},
    http::oauth,
    util,
};
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use url::Url;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS client_agents (
    client_id TEXT PRIMARY KEY, agent TEXT NOT NULL UNIQUE, at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS chosen_names (client_id TEXT PRIMARY KEY, agent TEXT NOT NULL) WITHOUT ROWID;
";

#[derive(Debug, Clone, Default)]
pub struct AgentInfo {
    pub name: String,
    pub label: String,
    pub redirect_hosts: Vec<String>,
    pub cimd_hosts: Vec<String>,
    /// Regular expressions that must match a whole metadata document URL.
    pub cimd_patterns: Vec<String>,
    /// Project link key, e.g. `claude_project`.
    pub link_key: Option<String>,
    /// `routine`, `coding-agent` or `captain`.
    pub guide_role: Option<String>,
    /// Exact redirect URIs, or prefixes that end in `/*`.
    pub redirect_uris: Vec<String>,
}

#[derive(Default)]
struct Preset {
    name: &'static str,
    label: &'static str,
    redirect_hosts: &'static [&'static str],
    cimd_hosts: &'static [&'static str],
    cimd_pattern: Option<&'static str>,
    link_key: Option<&'static str>,
    coding: bool,
}

const fn hosted(name: &'static str, label: &'static str, hosts: &'static [&'static str]) -> Preset {
    Preset { name, label, redirect_hosts: hosts, cimd_hosts: &[], cimd_pattern: None, link_key: None, coding: false }
}
const fn coding(name: &'static str, label: &'static str, cimd_pattern: Option<&'static str>) -> Preset {
    Preset { cimd_pattern, coding: true, ..hosted(name, label, &[]) }
}

const PRESETS: &[Preset] = &[
    Preset {
        cimd_hosts: &["claude.ai", "claude.com", "anthropic.com"],
        link_key: Some("claude_project"),
        ..hosted("claude", "Claude", &["claude.ai", "claude.com"])
    },
    Preset {
        cimd_hosts: &["chatgpt.com", "openai.com"],
        link_key: Some("chatgpt_project"),
        ..hosted("chatgpt", "ChatGPT", &["chatgpt.com", "openai.com"])
    },
    Preset { cimd_hosts: &["grok.com", "x.ai"], ..hosted("grok", "Grok", &["grok.com", "x.ai"]) },
    hosted("muse", "Muse", &["agent.meta.ai"]),
    hosted("gemini", "Gemini", &["oauth-redirect.googleusercontent.com"]),
    coding("claude-code", "Claude Code", Some(r"https://claude\.ai/oauth/claude-code-client-metadata")),
    coding("codex", "Codex", Some(r"https://chatgpt\.com/oauth/codex/(?:[^/?#]+/)?client\.json")),
    coding("goose", "Goose", Some(r"https://goose-docs\.ai/oauth/client-metadata\.json")),
    coding("opencode", "OpenCode", Some(r"https://opencode\.ai/oauth/opencode/client\.json")),
    coding("cursor", "Cursor", None),
    hosted("dsh", "DeepSeek", &[]),
];

impl From<&Preset> for AgentInfo {
    fn from(p: &Preset) -> Self {
        let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
        Self {
            name: p.name.into(),
            label: p.label.into(),
            redirect_hosts: owned(p.redirect_hosts),
            cimd_hosts: owned(p.cimd_hosts),
            cimd_patterns: p.cimd_pattern.iter().map(|s| s.to_string()).collect(),
            link_key: p.link_key.map(str::to_string),
            guide_role: p.coding.then(|| "coding-agent".to_string()),
            redirect_uris: vec![],
        }
    }
}

impl AgentInfo {
    /// Takes the members present in `v`: a block's `provides.agents` row, or a configured `match` section.
    fn take(&mut self, v: &Value) {
        let list = |key: &str| match v.get(key)? {
            Value::String(one) => Some(vec![one.clone()]),
            Value::Array(many) => Some(many.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()),
            _ => None,
        };
        let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        for (slot, key) in [
            (&mut self.redirect_uris, "redirect_uris"),
            (&mut self.redirect_hosts, "redirect_hosts"),
            (&mut self.cimd_hosts, "cimd_hosts"),
            (&mut self.cimd_patterns, "cimd_patterns"),
        ] {
            if let Some(found) = list(key) {
                *slot = found;
            }
        }
        if let Some(label) = text("label") {
            self.label = label;
        }
        self.link_key = text("link_key").or(self.link_key.take());
        self.guide_role = text("guide_role").or(self.guide_role.take());
    }

    /// Exact match of a client metadata document URL.
    pub fn matches_document(&self, url: &str) -> bool {
        self.cimd_patterns.iter().filter_map(|p| full_match(p)).any(|re| re.is_match(url))
    }

    fn matches_host(&self, redirect: Option<&str>, document: Option<&str>) -> bool {
        let under = |host: Option<&str>, list: &[String]| host.is_some_and(|h| list.iter().any(|d| is_under(h, d)));
        under(redirect, &self.redirect_hosts) || under(document, &self.cimd_hosts)
    }
}

/// `^[a-z0-9][a-z0-9-]{0,39}$` and not reserved.
pub fn valid_name(name: &str) -> bool {
    const RESERVED: &[&str] = &["slack", "local", "mailbox", "agent", "auto", "admin", "config", "core", "memory"];
    !name.is_empty()
        && name.len() <= 40
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !RESERVED.contains(&name)
}

pub fn is_preset(name: &str) -> bool {
    PRESETS.iter().any(|p| p.name == name)
}

/// Compiles a pattern that must match a whole text.
pub fn full_match(pattern: &str) -> Option<Regex> {
    Regex::new(&format!("^(?:{pattern})$")).ok()
}

/// Presets, or the agents of the `agents` section when there is one, then agents that blocks add.
pub fn registry(app: &SharedApp) -> Vec<AgentInfo> {
    let provided = provided(app);
    let mut out: Vec<AgentInfo> = match app.cfg.get("agents").and_then(Value::as_object) {
        None => PRESETS.iter().map(AgentInfo::from).collect(),
        Some(section) => section.iter().map(|(name, entry)| configured(name, entry, &provided)).collect(),
    };
    for info in provided.into_values().flatten() {
        if !out.iter().any(|a| a.name == info.name) {
            out.push(info);
        }
    }
    out
}

/// Agents that enabled blocks bring, by block name.
fn provided(app: &SharedApp) -> BTreeMap<String, Vec<AgentInfo>> {
    let rows = |v: &Value| {
        let agents = v.get("agents").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let known = agents.iter().filter_map(|row| {
            let name = row.get("id")?.as_str()?.to_string();
            let mut info = AgentInfo { label: name.clone(), name, ..Default::default() };
            info.take(row);
            Some(info)
        });
        known.collect::<Vec<_>>()
    };
    app.blocks().iter().map(|(name, block)| (name.clone(), rows(&block.manifest().provides))).collect()
}

fn configured(name: &str, entry: &Value, provided: &BTreeMap<String, Vec<AgentInfo>>) -> AgentInfo {
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    let from_block = text("from_block").and_then(|b| provided.get(b)).and_then(|agents| {
        let same = agents.iter().find(|a| a.name == name);
        same.or(agents.first()).cloned()
    });
    let preset = text("preset").unwrap_or(name);
    let base = from_block.or_else(|| PRESETS.iter().find(|p| p.name == preset).map(AgentInfo::from));
    let mut info = base.unwrap_or_else(|| AgentInfo { label: name.into(), ..Default::default() });
    info.name = name.into();
    info.take(entry);
    if let Some(rules) = entry.get("match") {
        info.take(rules);
    }
    info
}

/// Every agent that has a mailbox: registry, static keys, paired keys, OAuth clients. Sorted.
pub fn known(app: &SharedApp) -> Result<Vec<String>> {
    let mut out: BTreeSet<String> = registry(app).into_iter().map(|a| a.name).collect();
    out.extend(keyed(app));
    out.extend(pairing::agents(app)?);
    out.extend(oauth::clients(app)?.iter().filter_map(|c| c.get("agent")?.as_str().map(str::to_string)));
    Ok(out.into_iter().collect())
}

/// The agents to show in a list: those with a key or a sign-in, and the owner. A preset can be written to by name before
/// it connects, but it is no choice to offer.
pub fn connected(app: &SharedApp) -> Result<Vec<String>> {
    let mut out: BTreeSet<String> = keyed(app).collect();
    out.insert("owner".into());
    out.extend(pairing::agents(app)?);
    out.extend(oauth::clients(app)?.iter().filter_map(|c| c.get("agent")?.as_str().map(str::to_string)));
    out.extend(super::wakes::routines(app).into_iter().map(|r| r.agent));
    Ok(out.into_iter().collect())
}

/// Agents that static keys belong to.
pub(super) fn keyed(app: &SharedApp) -> impl Iterator<Item = String> {
    let mapped = app.cfg.inbox_keys();
    app.cfg.static_keys().into_keys().map(move |name| mapped.get(&name).cloned().unwrap_or(name))
}

pub fn is_known(app: &SharedApp, name: &str) -> Result<bool> {
    Ok(known(app)?.iter().any(|n| n == name))
}

/// The name of an agent for people: its label, or its mailbox name in capitals.
pub fn label(app: &SharedApp, name: &str) -> String {
    let label = registry(app).into_iter().find(|a| a.name == name).map(|a| a.label);
    label.filter(|l| l != name).unwrap_or_else(|| titled(name))
}

/// `grok-bot` as "Grok Bot". What `candidates` adds to tell apps of the same name apart is left out. The dashboard has
/// the same rule in `web/js/names.js`.
fn titled(name: &str) -> String {
    static ADDED: LazyLock<Regex> = LazyLock::new(|| Regex::new("^(.+)-([0-9a-f]{12})(?:-[0-9]+)?$").unwrap());
    let bare = ADDED.captures(name).filter(|c| c[2].contains(|d: char| d.is_ascii_digit()));
    let bare = bare.map_or_else(|| name.to_string(), |c| c[1].to_string());
    let word = |word: &str| match word {
        "ai" | "api" | "bb" | "ci" | "cli" | "mcp" | "pr" => word.to_uppercase(),
        "chatgpt" => "ChatGPT".into(),
        "deepseek" | "dsh" => "DeepSeek".into(),
        "github" => "GitHub".into(),
        "grokbot" => "Grok Bot".into(),
        "openclaw" => "OpenClaw".into(),
        "opencode" => "OpenCode".into(),
        _ => word.chars().take(1).flat_map(char::to_uppercase).chain(word.chars().skip(1)).collect(),
    };
    bare.split('-').map(word).collect::<Vec<_>>().join(" ")
}

/// The mailbox for a name as people write it: "Grok Bot", or "Hark" when one agent is called so.
pub fn by_label(app: &SharedApp, text: &str) -> Result<Option<String>> {
    let wanted = text.trim().to_lowercase();
    let mut found = connected(app)?.into_iter().filter(|name| label(app, name).to_lowercase() == wanted);
    Ok(found.next().filter(|_| found.next().is_none()))
}

/// Stable agent name for an OAuth client (docs/spec/20-http-auth.md 5.9).
pub fn name_for_client(
    app: &SharedApp,
    client_id: &str,
    client_name: Option<&str>,
    redirect_uri: &str,
) -> Result<String> {
    if let Some(name) = chosen_name(app, client_id)? {
        return Ok(name);
    }
    let redirect = plain_url(redirect_uri);
    let document = plain_url(client_id).filter(|u| u.scheme() == "https");
    if let Some(name) = from_source_names(app, redirect.as_ref(), document.as_ref()) {
        return Ok(name);
    }
    if let Some(name) = from_registry(app, client_id, redirect_uri, redirect.as_ref(), document.as_ref()) {
        return Ok(name);
    }
    // An app that starts over gets the name of its first try, which nobody else can use.
    if let Some((old, name)) = oauth::unfinished_twin(app, client_id)?
        && !pairing::agents(app)?.contains(&name)
        && take_over(app, &old, client_id, &name)?
    {
        return Ok(name);
    }
    let names = Names::of(app, client_id)?;
    let slug = util::slugify(client_name.unwrap_or_default());
    app.store.tx(|c| {
        let prior: Option<String> =
            c.query_row("SELECT agent FROM client_agents WHERE client_id=?1", [client_id], |r| r.get(0)).optional()?;
        // Kept unless someone else got the name while this client held no grant.
        if let Some(prior) = prior.filter(|p| names.own.contains(p) || !names.taken.contains(p)) {
            return Ok(prior);
        }
        for name in candidates(&slug, client_id).filter(|n| valid_name(n) && names.free(n)) {
            let free = c
                .query_row("SELECT 1 FROM client_agents WHERE agent=?1 AND client_id<>?2", [&name, client_id], |_| {
                    Ok(())
                })
                .optional()?
                .is_none();
            if free {
                c.execute(
                    "INSERT OR REPLACE INTO client_agents VALUES (?1,?2,?3)",
                    params![client_id, name, util::now()],
                )?;
                return Ok(name);
            }
        }
        Err(Error::internal("no free agent name for this client"))
    })
}

/// Moves a name from a registration that was given up to a new one of the same app. False when either has moved on.
fn take_over(app: &SharedApp, old: &str, new: &str, name: &str) -> Result<bool> {
    app.store.tx(|c| {
        let known: bool =
            c.query_row("SELECT EXISTS (SELECT 1 FROM client_agents WHERE client_id=?1)", [new], |r| r.get(0))?;
        if known
            || c.execute(
                "UPDATE client_agents SET client_id=?2, at=?4 WHERE client_id=?1 AND agent=?3",
                params![old, new, name, util::now()],
            )? == 0
        {
            return Ok(false);
        }
        c.execute("DELETE FROM oauth_codes WHERE client_id=?1", [old])?;
        c.execute("UPDATE oauth_clients SET agent=NULL WHERE id=?1", [old])?;
        Ok(true)
    })
}

/// The name the owner gave a client that signs in with OAuth, unless someone else has it by now.
fn chosen_name(app: &SharedApp, client_id: &str) -> Result<Option<String>> {
    let sql = "SELECT agent FROM chosen_names WHERE client_id=?1";
    let chosen: Option<String> = app.store.with(|c| Ok(c.query_row(sql, [client_id], |r| r.get(0)).optional()?))?;
    let Some(name) = chosen else { return Ok(None) };
    let names = Names::of(app, client_id)?;
    Ok(Some(name).filter(|n| names.own.contains(n) || !names.taken.contains(n)))
}

/// Notes the new name of an agent for all of its clients. The rename itself is the caller's.
pub(super) fn choose_name(c: &rusqlite::Connection, agent: &str, name: &str) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO chosen_names SELECT id, ?2 FROM oauth_clients WHERE agent=?1",
        params![agent, name],
    )?;
    Ok(())
}

/// The slug, then `<slug>-<hash>`, `<slug>-<hash>-2`, ... each cut to the 40 characters of an agent name.
fn candidates(slug: &str, client_id: &str) -> impl Iterator<Item = String> {
    let cut = |text: &str, len: usize| text.chars().take(len).collect::<String>().trim_end_matches('-').to_string();
    let hash = util::sha256_hex(client_id)[..12].to_string();
    let base = if slug.is_empty() { "oauth" } else { slug }.to_string();
    let plain = Some(cut(slug, 40)).filter(|s| !s.is_empty());
    plain.into_iter().chain((1..1000).map(move |n| {
        let suffix = if n == 1 { format!("-{hash}") } else { format!("-{hash}-{n}") };
        format!("{}{suffix}", cut(&base, 40 - suffix.len()))
    }))
}

/// Agent names in use, as seen by one client.
#[derive(Default)]
struct Names {
    /// Names of this client's live grants.
    own: BTreeSet<String>,
    /// Names that belong to someone else.
    taken: BTreeSet<String>,
    /// Names a route mentions.
    routed: BTreeSet<String>,
}

impl Names {
    fn free(&self, name: &str) -> bool {
        !self.taken.contains(name) && !self.routed.contains(name)
    }

    fn of(app: &SharedApp, client_id: &str) -> Result<Self> {
        let mut out = Self::default();
        for client in oauth::clients(app)? {
            let text = |key: &str| client.get(key).and_then(Value::as_str).unwrap_or_default();
            let side = if text("client_id") == client_id { &mut out.own } else { &mut out.taken };
            side.insert(text("agent").to_string());
        }
        out.taken.insert("owner".into());
        out.taken.extend(PRESETS.iter().map(|p| p.name.to_string()));
        out.taken.extend(registry(app).into_iter().map(|a| a.name));
        out.taken.extend(app.cfg.static_keys().into_keys());
        out.taken.extend(app.cfg.inbox_keys().into_values());
        out.taken.extend(pairing::agents(app)?);
        let approved = oauth::approved_agent(app, client_id)?;
        out.taken.extend(access::owner_agents(app)?.into_iter().filter(|name| Some(name) != approved.as_ref()));
        for route in super::routes::list(app)? {
            let target = route.get("target").and_then(|t| t.get("agent"));
            let names = [route.get("agent"), target].into_iter().flatten();
            out.routed.extend(names.filter_map(|v| v.as_str().map(str::to_string)));
        }
        Ok(out)
    }
}

/// `None` for text that is not a URL, or one whose host could be misread.
fn plain_url(text: &str) -> Option<Url> {
    if text.contains('\\') {
        return None;
    }
    Url::parse(text)
        .ok()
        .filter(|u| u.username().is_empty() && u.password().is_none() && !authority(text).contains('@'))
}

fn authority(text: &str) -> &str {
    text.split_once("://").map_or("", |(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
}

fn is_under(host: &str, domain: &str) -> bool {
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    host == domain || host.strip_suffix(domain.as_str()).is_some_and(|rest| rest.ends_with('.'))
}

fn https_host(url: Option<&Url>) -> Option<&str> {
    url.filter(|u| u.scheme() == "https").and_then(Url::host_str)
}

fn from_source_names(app: &SharedApp, redirect: Option<&Url>, document: Option<&Url>) -> Option<String> {
    let names = app.cfg.get("auth.source_names")?.as_object()?;
    let loopback = redirect.and_then(Url::host_str).filter(|h| address::is_loopback(h));
    let hosts: Vec<&str> = [https_host(redirect), loopback, https_host(document)].into_iter().flatten().collect();
    let matching = names.iter().filter(|(domain, _)| hosts.iter().any(|h| is_under(h, domain)));
    matching.max_by_key(|(domain, _)| domain.len())?.1.as_str().map(str::to_string)
}

fn from_registry(
    app: &SharedApp,
    client_id: &str,
    redirect_uri: &str,
    redirect: Option<&Url>,
    document: Option<&Url>,
) -> Option<String> {
    let agents = registry(app);
    let (redirect_host, document_host) = (https_host(redirect), https_host(document));
    let by_document = document.and_then(|_| agents.iter().find(|a| a.matches_document(client_id)));
    let by_uri = || agents.iter().find(|a| a.redirect_uris.iter().any(|p| uri_matches(p, redirect_uri)));
    let by_host = || agents.iter().find(|a| a.matches_host(redirect_host, document_host));
    by_document.or_else(by_uri).or_else(by_host).map(|a| a.name.clone())
}

/// Exact, or a prefix pattern that ends in `/*`.
fn uri_matches(pattern: &str, uri: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) if prefix.ends_with('/') => plain_url(uri).is_some() && uri.starts_with(prefix),
        _ => pattern == uri,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    fn app(root: Value) -> SharedApp {
        App::for_tests(test_config(root))
    }

    fn name(app: &SharedApp, id: &str, client: &str, redirect: &str) -> String {
        name_for_client(app, id, Some(client).filter(|c| !c.is_empty()), redirect).unwrap()
    }

    #[test]
    fn presets_without_a_section() {
        let app = app(json!({}));
        let names = ["chatgpt", "claude", "claude-code", "codex", "cursor", "dsh", "gemini", "goose", "grok", "muse"];
        assert_eq!(known(&app).unwrap(), [&names[..], &["opencode", "owner"]].concat());
        assert_eq!(label(&app, "dsh"), "DeepSeek");
        assert_eq!(label(&app, "helper"), "Helper");
        assert!(is_known(&app, "codex").unwrap() && !is_known(&app, "helper").unwrap());
    }

    #[test]
    fn owner_access_keeps_a_name_from_new_clients() {
        let app = app(json!({"auth": {"owner_agents": "boss"}}));
        let on = json!({"owner_access": true});
        access::change(&app, &access::owner_session("session:1"), "helper", on.as_object().unwrap()).unwrap();
        let hashed = |slug: &str, id: &str| format!("{slug}-{}", &util::sha256_hex(id)[..12]);
        assert_eq!(name(&app, "cb_new", "Helper", "https://a.example/cb"), hashed("helper", "cb_new"));
        assert_eq!(name(&app, "cb_new2", "Boss", "https://a.example/cb"), hashed("boss", "cb_new2"));
        // The client the owner approved under this name gets it back after its tokens expired.
        let sql = "INSERT INTO oauth_clients (id, kind, redirect_uris, auth_method, agent, created_at)
                   VALUES ('cb_old', 'dynamic', '[]', 'none', 'helper', 0)";
        app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
        assert_eq!(name(&app, "cb_old", "Helper", "https://a.example/cb"), "helper");
    }

    #[test]
    fn a_section_selects_and_relabels() {
        let app = app(json!({"agents": {
            "claude": null,
            "helper": {"preset": "grok", "label": "Helper", "match": {"redirect_hosts": "helper.example.com"}},
            "bare": {"link_key": "bare_project"},
        }}));
        let all = registry(&app);
        assert_eq!(all.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["claude", "helper", "bare"]);
        assert_eq!(
            (all[1].label.as_str(), &all[1].redirect_hosts),
            ("Helper", &vec!["helper.example.com".to_string()])
        );
        assert_eq!(all[1].cimd_hosts, ["grok.com", "x.ai"], "what the entry leaves out comes from the preset");
        assert_eq!(all[2].link_key.as_deref(), Some("bare_project"));
        assert_eq!(name(&app, "cb_1", "x", "https://eu.helper.example.com/cb"), "helper");
        assert_eq!(known(&app).unwrap(), ["bare", "claude", "codex", "helper", "owner"]);
    }

    #[test]
    fn clients_match_presets() {
        let app = app(json!({}));
        for (id, redirect, want) in [
            ("cb_1", "https://claude.ai/api/mcp/auth_callback", "claude"),
            ("cb_2", "https://www.chatgpt.com/cb", "chatgpt"),
            ("https://claude.ai/oauth/claude-code-client-metadata", "http://localhost:1/cb", "claude-code"),
            ("https://claude.ai/oauth/other", "http://localhost:1/cb", "claude"),
            ("https://chatgpt.com/oauth/codex/client.json", "http://localhost:1/cb", "codex"),
            ("https://chatgpt.com/oauth/codex/v2/client.json", "http://localhost:1/cb", "codex"),
            ("https://chatgpt.com/oauth/codex/a/b/client.json", "http://localhost:1/cb", "chatgpt"),
            ("https://docs.anthropic.com/x", "http://localhost:1/cb", "claude"),
        ] {
            assert_eq!(name(&app, id, "Whatever", redirect), want, "{id}");
        }
        for (n, redirect) in [
            "https://claude.ai.evil.com/cb",
            "https://notclaude.ai/cb",
            "https://claude.ai@evil.com/cb",
            "https://me@claude.ai/cb",
            "https://claude.ai\\@evil.com/cb",
            "http://claude.ai/cb",
        ]
        .into_iter()
        .enumerate()
        {
            let got = name(&app, &format!("cb_evil{n}"), "Claude", redirect);
            assert!(got.starts_with("claude-") && got.len() == 19, "{redirect} gives {got}");
        }
    }

    #[test]
    fn source_names_win() {
        let app =
            app(json!({"auth": {"source_names": {"claude.ai": "mine", "eu.claude.ai": "eu", "localhost": "dev"}}}));
        assert_eq!(name(&app, "a", "", "https://claude.ai/cb"), "mine");
        assert_eq!(name(&app, "a", "", "https://x.eu.claude.ai/cb"), "eu");
        assert_eq!(name(&app, "a", "", "http://localhost:99/cb"), "dev");
        assert_eq!(name(&app, "https://claude.ai/oauth/claude-code-client-metadata", "", "app://cb"), "mine");
        assert_eq!(name(&app, "a", "", "https://claude.com/cb"), "claude");
    }

    #[test]
    fn free_slugs_and_stable_names() {
        let app = app(json!({"auth": {"owner_agents": ["boss"]}}));
        let cb = "https://tool.example/cb";
        assert_eq!(name(&app, "one", "My Tool!", cb), "my-tool");
        let second = name(&app, "two", "My Tool", cb);
        assert!(second.starts_with("my-tool-") && valid_name(&second));
        assert_eq!(name(&app, "one", "My Tool!", cb), "my-tool");
        assert_eq!(name(&app, "two", "My Tool", cb), second);
        assert_eq!(name(&app, "one", "New Name", cb), "my-tool", "a client keeps its name");
        assert!(name(&app, "three", "", cb).starts_with("oauth-"));
        for used in ["codex", "Owner", "boss", "memory", "Claude Code"] {
            let got = name(&app, &format!("id-{used}"), used, cb);
            assert_ne!(got, util::slugify(used));
        }
        let long = "x".repeat(60);
        assert_eq!(name(&app, "l1", &long, cb).len(), 40);
        assert!(valid_name(&name(&app, "l2", &long, cb)));
    }

    #[test]
    fn names_for_people() {
        for (name, want) in [
            ("grok-bot", "Grok Bot"),
            ("owner", "Owner"),
            ("hark-1aa1e45a8239", "Hark"),
            ("hark-1aa1e45a8239-2", "Hark"),
            ("my-cli", "My CLI"),
            ("team-abcdefabcdef", "Team Abcdefabcdef"),
        ] {
            assert_eq!(titled(name), want);
        }
    }

    #[test]
    fn hash_collisions_count_up() {
        let names: Vec<String> = candidates("a", "id").take(4).collect();
        let hash = &util::sha256_hex("id")[..12];
        assert_eq!(names, ["a".into(), format!("a-{hash}"), format!("a-{hash}-2"), format!("a-{hash}-3")]);
        assert_eq!(candidates("", "id").next().unwrap(), format!("oauth-{hash}"));
    }
}
