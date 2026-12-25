//! Settings of the block, checked once at startup, and which repository belongs where.

use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{claims, modes, projects},
    types::Caller,
};
use axum::http::HeaderName;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

/// `owner/name` in lower case, or `None` when it cannot be a repository.
pub fn repo_name(text: &str) -> Option<String> {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{1,100}/[A-Za-z0-9_.-]{1,100}$").unwrap());
    let ok = NAME.is_match(text) && !text.ends_with("/.") && !text.ends_with("/..");
    ok.then(|| text.to_lowercase())
}

/// A GitHub id: a positive 63-bit number, given as a number or as digits.
pub fn id(value: &Value) -> Option<i64> {
    let id = match value {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) if !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok()?,
        _ => return None,
    };
    (id > 0).then_some(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signature {
    Standard,
    Stripe,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sink {
    #[serde(skip)]
    pub name: String,
    url: Option<String>,
    url_env: Option<String>,
    pub signature: Option<Signature>,
    pub secret_env: Option<String>,
    header: Option<String>,
    signature_envelope: Option<Envelope>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Envelope {
    Body,
}

impl Sink {
    /// Receiver address; `None` while it is not set or unusable.
    pub fn url(&self, app: &SharedApp) -> Option<url::Url> {
        let text = self.url.clone().or_else(|| claims::secret(app, self.url_env.as_deref()?))?;
        url::Url::parse(text.trim()).ok().filter(|u| matches!(u.scheme(), "https" | "http") && u.has_host())
    }
    pub fn header(&self) -> &str {
        self.header.as_deref().unwrap_or("Stripe-Signature")
    }
    /// True when the signature also goes into the body.
    pub fn in_body(&self) -> bool {
        self.signature_envelope.is_some() && self.signature != Some(Signature::Stripe)
    }

    fn check(&self, path: &str) -> Result<()> {
        let bad = |what: &str| Err(Error::invalid(format!("{path}: {what}")));
        if self.url.is_some() == self.url_env.is_some() {
            return bad("set either url or url_env");
        }
        if self.signature == Some(Signature::Stripe) && self.secret_env.is_none() {
            return bad("signature stripe needs secret_env");
        }
        if self.signature.is_none() && self.secret_env.is_some() {
            return bad("secret_env needs signature standard or stripe");
        }
        if let Some(name) = &self.header {
            if self.signature != Some(Signature::Stripe) {
                return bad("header is only for signature stripe");
            }
            let reserved = ["content-type", "idempotency-key", "user-agent"];
            if HeaderName::from_bytes(name.as_bytes()).map_or(true, |n| reserved.contains(&n.as_str())) {
                return bad("header cannot be used for the signature");
            }
        }
        Ok(())
    }
}

/// One repository of a configured space.
#[derive(Debug)]
struct Member {
    repo: String,
    /// The key of `channels` as written, which the mode settings are found under.
    key: Option<String>,
    project: Option<String>,
}

#[derive(Debug)]
struct Space {
    label: String,
    owner_ids: Option<Vec<i64>>,
    members: Vec<Member>,
}

#[derive(Debug)]
pub struct Settings {
    pub block: String,
    pub secret_env: String,
    pub app_id_env: String,
    pub installation_env: String,
    pub key_env: String,
    pub token_env: String,
    pub api_url: String,
    app_id: Option<i64>,
    installation_id: Option<i64>,
    owner_ids: Vec<i64>,
    pub sinks: BTreeMap<String, Sink>,
    /// Lower-case repository or `owner/*`, with the sinks of its events.
    routes: Vec<(String, Vec<String>)>,
    spaces: Vec<Space>,
}

/// Where the events of a repository are handled.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub space: String,
    pub repo: String,
    pub key: Option<String>,
    pub project: Option<String>,
    owner_ids: Vec<i64>,
}

impl Place {
    /// Names its mode can be set under.
    pub fn names(&self) -> Vec<&str> {
        std::iter::once(self.repo.as_str()).chain(self.key.as_deref()).collect()
    }
    /// Visibility resources that admit its senders.
    pub fn resources(&self) -> [String; 2] {
        [format!("channel:{}/{}", self.space, self.repo), format!("channel:github/{}", self.repo)]
    }
    pub fn is_owner(&self, id: i64) -> bool {
        self.owner_ids.contains(&id)
    }
}

pub enum Placement {
    At(Place),
    /// Linked to several projects, so nothing says which one is meant.
    Ambiguous,
    Unknown,
}

impl Settings {
    pub fn read(cfg: &BlockCfg) -> Result<Self> {
        let path = format!("blocks.{}", cfg.name);
        let env = |key: &str, default: &str| cfg.str(key).unwrap_or(default).to_string();
        let number = |key: &str| match cfg.get(key).filter(|v| !v.is_null()) {
            Some(v) => id(v).map(Some).ok_or_else(|| Error::invalid(format!("{path}.{key}: use a GitHub id"))),
            None => Ok(None),
        };
        let mut out = Self {
            block: cfg.name.clone(),
            secret_env: env("secret_env", "GITHUB_WEBHOOK_SECRET"),
            app_id_env: env("app_id_env", "GITHUB_APP_ID"),
            installation_env: env("installation_id_env", "GITHUB_INSTALLATION_ID"),
            key_env: env("private_key_env", "GITHUB_APP_PRIVATE_KEY"),
            token_env: env("token_env", "GITHUB_TOKEN"),
            api_url: env("api_url", "https://api.github.com").trim_end_matches('/').to_string(),
            app_id: number("app_id")?,
            installation_id: number("installation_id")?,
            owner_ids: owner_ids(cfg.get("owner_ids"), &path)?.unwrap_or_default(),
            sinks: BTreeMap::new(),
            routes: vec![],
            spaces: vec![],
        };
        let names = [&out.secret_env, &out.app_id_env, &out.installation_env, &out.key_env, &out.token_env];
        if BTreeSet::from(names).len() < names.len() {
            return Err(Error::invalid(format!("{path}: give every credential variable its own name")));
        }
        for (name, raw) in members(cfg.get("sinks"), &format!("{path}.sinks"))? {
            let path = format!("{path}.sinks.{name}");
            let sink: Sink = serde_json::from_value(raw.clone()).map_err(|e| Error::invalid(format!("{path}: {e}")))?;
            sink.check(&path)?;
            out.sinks.insert(name.clone(), Sink { name: name.clone(), ..sink });
        }
        for (repo, raw) in members(cfg.get("routes"), &format!("{path}.routes"))? {
            out.add_route(repo, raw, &format!("{path}.routes.{repo}"))?;
        }
        for (label, raw) in members(cfg.get("spaces"), &format!("{path}.spaces"))? {
            out.add_space(label, raw, &format!("{path}.spaces.{label}"))?;
        }
        Ok(out)
    }

    fn add_route(&mut self, repo: &str, raw: &Value, path: &str) -> Result<()> {
        let bad = |what: &str| Error::invalid(format!("{path}: {what}"));
        let name = match repo.strip_suffix("/*") {
            Some(owner) => repo_name(&format!("{owner}/x")).map(|n| format!("{}*", &n[..n.len() - 1])),
            None => repo_name(repo),
        };
        let name = name.ok_or_else(|| bad("use owner/repo or owner/*"))?;
        let sinks: Vec<String> = match raw {
            Value::Null => vec![],
            Value::String(s) => vec![s.clone()],
            _ => serde_json::from_value(raw.clone()).map_err(|_| bad("use a list of sinks"))?,
        };
        if let Some(sink) = sinks.iter().find(|s| !self.sinks.contains_key(*s)) {
            return Err(bad(&format!("there is no sink '{sink}'")));
        }
        self.routes.push((name, sinks));
        Ok(())
    }

    fn add_space(&mut self, label: &str, raw: &Value, path: &str) -> Result<()> {
        let bad = |what: String| Error::invalid(format!("{path}: {what}"));
        if !raw.is_object() && !raw.is_null() {
            return Err(bad("use a mapping".into()));
        }
        modes::check_config(raw, path)?;
        let project = raw["project"].as_str().map(str::to_string);
        let mut repos = vec![];
        match &raw["repo"] {
            Value::Null => repos.extend(repo_name(label).map(|repo| (repo, None, project.clone()))),
            v => {
                let repo = v.as_str().and_then(repo_name).ok_or_else(|| bad("repo must be owner/repo".into()))?;
                repos.push((repo, None, project.clone()));
            }
        }
        for (key, own) in members(raw.get("channels"), &format!("{path}.channels"))? {
            let repo = repo_name(key).ok_or_else(|| bad(format!("channels.{key} must be owner/repo")))?;
            if repos.iter().any(|(r, ..)| *r == repo) {
                continue;
            }
            let project = own["project"].as_str().map(str::to_string).or_else(|| project.clone());
            repos.push((repo, Some(key.clone()), project));
        }
        if repos.is_empty() {
            return Err(bad("name its repository in repo".into()));
        }
        for (repo, ..) in &repos {
            if let Some(other) = self.spaces.iter().find(|s| s.members.iter().any(|m| m.repo == *repo)) {
                return Err(bad(format!("{repo} already belongs to space {}", other.label)));
            }
        }
        let members = repos.into_iter().map(|(repo, key, project)| Member { repo, key, project }).collect();
        let owner_ids = owner_ids(raw.get("owner_ids"), path)?;
        self.spaces.push(Space { label: label.into(), owner_ids, members });
        Ok(())
    }

    pub fn app_id(&self, app: &SharedApp) -> Option<i64> {
        self.app_id.or_else(|| id(&claims::secret(app, &self.app_id_env)?.trim().into()))
    }
    /// True when the App id comes from the settings rather than from a credential.
    pub fn has_app_id(&self) -> bool {
        self.app_id.is_some()
    }
    pub fn installation_id(&self, app: &SharedApp) -> Option<i64> {
        self.installation_id.or_else(|| id(&claims::secret(app, &self.installation_env)?.trim().into()))
    }

    /// Numbers of routes, routes with sinks, repositories in spaces, and those bound to a project.
    pub fn counts(&self) -> [usize; 4] {
        let members = || self.spaces.iter().flat_map(|s| &s.members);
        [
            self.routes.len(),
            self.routes.iter().filter(|(_, sinks)| !sinks.is_empty()).count(),
            members().count(),
            members().filter(|m| m.project.is_some()).count(),
        ]
    }

    /// Sinks of a repository: those of its own route and of its owner's, each once.
    pub fn sinks_for(&self, repo: &str) -> Vec<&Sink> {
        let names: BTreeSet<&String> =
            self.routes.iter().filter(|(route, _)| covers(route, repo)).flat_map(|(_, sinks)| sinks).collect();
        names.into_iter().filter_map(|n| self.sinks.get(n)).collect()
    }

    pub fn place(&self, app: &SharedApp, repo: &str) -> Result<Placement> {
        let linked = projects::by_repo(app, repo)?;
        let only = || if let [one] = linked.as_slice() { Some(one.clone()) } else { None };
        let found = self.spaces.iter().find_map(|s| Some((s, s.members.iter().find(|m| m.repo == repo)?)));
        if let Some((space, member)) = found {
            return Ok(Placement::At(Place {
                space: space.label.clone(),
                repo: repo.into(),
                key: member.key.clone(),
                project: member.project.clone().or_else(only),
                owner_ids: space.owner_ids.clone().unwrap_or_else(|| self.owner_ids.clone()),
            }));
        }
        if linked.len() != 1 && !self.routes.iter().any(|(route, _)| covers(route, repo)) {
            return Ok(if linked.is_empty() { Placement::Unknown } else { Placement::Ambiguous });
        }
        Ok(Placement::At(Place {
            space: repo.into(),
            repo: repo.into(),
            key: None,
            project: only(),
            owner_ids: self.owner_ids.clone(),
        }))
    }

    /// Repositories named in a space, an exact route or a project, in that order.
    pub fn registered(&self, app: &SharedApp) -> Result<Vec<Place>> {
        let mut repos: Vec<String> = self.spaces.iter().flat_map(|s| &s.members).map(|m| m.repo.clone()).collect();
        repos.extend(self.routes.iter().filter(|(r, _)| !r.ends_with("/*")).map(|(r, _)| r.clone()));
        for project in projects::all(app, false)? {
            let linked = project["links"]["repos"].as_array().into_iter().flatten();
            repos.extend(linked.filter_map(|r| repo_name(r.as_str()?)));
        }
        let mut seen = BTreeSet::new();
        repos.retain(|r| seen.insert(r.clone()));
        let places = repos.iter().map(|repo| match self.place(app, repo)? {
            Placement::At(place) => Ok(Some(place)),
            _ => Ok(None),
        });
        places.filter_map(Result::transpose).collect()
    }

    pub fn is_registered(&self, app: &SharedApp, repo: &str) -> Result<bool> {
        Ok(self.registered(app)?.iter().any(|p| p.repo == repo))
    }

    /// The block acting on its own.
    pub fn caller(&self) -> Caller {
        Caller::system(&self.block)
    }
}

fn covers(route: &str, repo: &str) -> bool {
    match route.strip_suffix('*') {
        Some(owner) => repo.starts_with(owner),
        None => route == repo,
    }
}

fn members<'a>(value: Option<&'a Value>, path: &str) -> Result<&'a Map<String, Value>> {
    static NONE: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
    match value {
        None | Some(Value::Null) => Ok(&NONE),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err(Error::invalid(format!("{path}: use a mapping"))),
    }
}

fn owner_ids(value: Option<&Value>, path: &str) -> Result<Option<Vec<i64>>> {
    let bad = || Error::invalid(format!("{path}.owner_ids: use a list of numeric GitHub user ids"));
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) => list.iter().map(id).collect::<Option<_>>().map(Some).ok_or_else(bad),
        Some(_) => Err(bad()),
    }
}
