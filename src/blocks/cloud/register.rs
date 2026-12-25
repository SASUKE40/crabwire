//! `cloud_session_register`: what each service needs to know, which credential it uses, and the page where the owner
//! enters that credential or approves the start of new sessions.

use super::{bb, http::valid_id, keys, sessions};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        agents, audit,
        claims::{self, Field, Kind, Then},
        projects,
    },
    net,
    types::*,
    util,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Service {
    Devin,
    Tembo,
    Factory,
    GithubCopilot,
    Hoplite,
    Multica,
    Boxes,
    Paradev,
    Bb,
}
use Service::*;

pub(super) const SERVICES: [Service; 9] = [Devin, Tembo, Factory, GithubCopilot, Hoplite, Multica, Boxes, Paradev, Bb];

impl Service {
    pub fn id(self) -> &'static str {
        match self {
            Devin => "devin",
            Tembo => "tembo",
            Factory => "factory",
            GithubCopilot => "github-copilot",
            Hoplite => "hoplite",
            Multica => "multica",
            Boxes => "boxes",
            Paradev => "paradev",
            Bb => "bb",
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            Devin => "Devin",
            Tembo => "Tembo",
            Factory => "Factory",
            GithubCopilot => "GitHub Copilot",
            Hoplite => "Hoplite",
            Multica => "Multica",
            Boxes => "Boxes",
            Paradev => "Paradev",
            Bb => "bb",
        }
    }
    fn env(self) -> &'static str {
        match self {
            Devin => "DEVIN_API_KEY",
            Tembo => "TEMBO_API_KEY",
            Factory => "FACTORY_API_KEY",
            GithubCopilot => "GITHUB_COPILOT_USER_TOKEN",
            Hoplite => "HOPLITE_API_KEY",
            Multica => "MULTICA_TOKEN",
            Boxes => "BOXES_AUTOMATION_SECRET",
            Paradev => "PARADEV_API_KEY",
            Bb => "BB_DEVICE_ACCESS",
        }
    }
    /// Where requests go when the registration names no address.
    pub fn base(self) -> &'static str {
        match self {
            Devin => "https://api.devin.ai",
            Tembo => "https://api.tembo.io",
            Factory => "https://api.factory.ai/api/v0",
            GithubCopilot => "https://api.github.com",
            Hoplite => "https://api.hoplite.sh",
            Multica => "https://api.multica.ai",
            Paradev => "https://api.superset.sh",
            Boxes | Bb => "",
        }
    }
    /// Required and optional settings.
    fn settings(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Devin => (&["account", "session"], &[]),
            Tembo | Hoplite => (&["session"], &[]),
            Factory => (&[], &["session", "account", "mention"]),
            GithubCopilot => (&["account"], &[]),
            Multica => (&["session", "account", "mention"], &["url"]),
            Boxes => (&["url", "session"], &[]),
            Paradev => (&["workspace", "account"], &["session", "provider"]),
            Bb => (&["url"], &["session", "workspace", "provider"]),
        }
    }
}

/// The cloud session that mail for an agent wakes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Registration {
    pub agent: String,
    pub service: Service,
    pub session: Option<String>,
    pub account: Option<String>,
    /// Without a slash at the end.
    pub url: Option<String>,
    /// crabwire project; mail of other projects does not wake the session.
    pub project: Option<String>,
    pub mention: Option<String>,
    pub workspace: Option<String>,
    pub provider: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Args {
    app: String,
    session: Option<String>,
    account: Option<String>,
    url: Option<String>,
    project: Option<String>,
    mention: Option<String>,
    workspace: Option<String>,
    provider: Option<String>,
    agent: Option<String>,
}

/// Unit tests answer from a server on this machine.
pub(super) fn is_test_server(url: &str) -> bool {
    cfg!(test) && url.starts_with("http://127.0.0.1:")
}

fn check_url(service: Service, raw: &str) -> Result<Option<String>> {
    if is_test_server(raw) {
        return Ok(Some(raw.trim_end_matches('/').to_string()));
    }
    let url = net::check_public_url(raw).map_err(|e| Error::invalid(format!("Check url: {}.", e.message)))?;
    if service != Boxes && url.query().is_some() {
        return Err(Error::invalid("Check url: it must not have a query."));
    }
    let text = url.as_str().trim_end_matches('/').to_string();
    Ok(Some(text).filter(|t| t != service.base()))
}

/// `owner/repo`
fn is_repo(text: &str) -> bool {
    let word = |s: &str, more: &[u8]| {
        !s.is_empty() && s.len() <= 100 && s.bytes().all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
    };
    text.split_once('/').is_some_and(|(owner, repo)| {
        word(owner, b"-") && !owner.starts_with('-') && word(repo, b"-_.") && !matches!(repo, "." | "..")
    })
}

impl Registration {
    fn read(a: Args, agent: String) -> Result<Self> {
        let wanted = a.app.trim().to_lowercase();
        let service = SERVICES.into_iter().find(|s| s.id() == wanted).ok_or_else(|| {
            let known: Vec<_> = SERVICES.iter().map(|s| s.id()).collect();
            Error::invalid(format!("app must be one of: {}.", known.join(", ")))
        })?;
        let clean = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let mut out = Self {
            agent,
            service,
            session: clean(a.session),
            account: clean(a.account),
            url: clean(a.url),
            project: clean(a.project),
            mention: clean(a.mention),
            workspace: clean(a.workspace),
            provider: clean(a.provider),
        };
        out.check()?;
        if let Some(url) = &out.url {
            out.url = check_url(service, url)?;
        }
        Ok(out)
    }

    fn check(&self) -> Result<()> {
        let id = self.service.id();
        let given = [
            ("session", &self.session),
            ("account", &self.account),
            ("url", &self.url),
            ("mention", &self.mention),
            ("workspace", &self.workspace),
            ("provider", &self.provider),
        ];
        let (required, optional) = self.service.settings();
        for (name, value) in given {
            let known = required.contains(&name) || optional.contains(&name);
            match value {
                None if required.contains(&name) => {
                    return Err(Error::invalid(format!("{id} needs {}.", required.join(", "))));
                }
                Some(_) if !known => return Err(Error::invalid(format!("{id} does not use {name}."))),
                Some(v) if name == "account" && self.service == GithubCopilot && !is_repo(v) => {
                    return Err(Error::invalid("account must be a repository, written as owner/repo."));
                }
                Some(v) if name != "url" && self.service != GithubCopilot && !valid_id(v) => {
                    return Err(Error::invalid(format!(
                        "{name} must be an id: letters, digits and _ . : - (at most 200)."
                    )));
                }
                _ => {}
            }
        }
        let some = |list: &[&Option<String>]| list.iter().any(|v| v.is_some());
        match self.service {
            Factory if self.account.is_some() && self.mention.is_some() => {
                Err(Error::invalid("factory takes an environment (account) or a computer (mention), not both."))
            }
            Factory if !some(&[&self.session, &self.account, &self.mention]) => Err(Error::invalid(
                "factory needs session, or account (an environment) or mention (a computer) to start one.",
            )),
            Paradev if !some(&[&self.session, &self.provider]) => {
                Err(Error::invalid("paradev needs session, or provider to start one."))
            }
            Bb if !some(&[&self.session, &self.workspace]) => {
                Err(Error::invalid("bb needs session, or workspace (a bb project) to start a thread."))
            }
            _ => Ok(()),
        }
    }

    /// Whether a wake can start a new session, which only the owner may allow.
    fn starts_sessions(&self) -> bool {
        match self.service {
            Factory => self.account.is_some() || self.mention.is_some(),
            GithubCopilot | Paradev | Bb => true,
            _ => false,
        }
    }

    /// Scheme and host the credential is sent to.
    pub fn origin(&self) -> String {
        let url = self.url.as_deref().unwrap_or(self.service.base());
        url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
    }

    /// Name of the credential. One that belongs to a host of the agent's choice is saved for that host alone.
    pub fn env(&self) -> String {
        let env = self.service.env();
        let of = |text: &str| format!("{env}_{}", util::sha256_hex(text)[..16].to_uppercase());
        match (self.service, &self.url) {
            (Bb, _) => of(&format!("{} {}", self.origin(), self.agent)),
            (_, Some(_)) => of(&self.origin()),
            _ => env.into(),
        }
    }

    /// What the owner agrees to.
    fn describe(&self) -> String {
        let host = self.url.as_ref().map(|_| format!("host {}", self.origin()));
        let named = |name: &str, value: &Option<String>| value.as_ref().map(|v| format!("{name} {v}"));
        let place = match self.service {
            GithubCopilot => named("repository", &self.account),
            Factory => named("environment", &self.account).or(named("computer", &self.mention)),
            _ => named("account", &self.account),
        };
        let parts =
            [host, place, named("workspace", &self.workspace), named("session", &self.session)].into_iter().flatten();
        let parts: Vec<String> = parts.collect();
        let what = if self.starts_sessions() { "start and prompt" } else { "prompt" };
        let title = self.service.title();
        format!("Let mail for {} {what} {title} sessions ({})", self.agent, parts.join(", "))
    }
}

/// The agent whose mail wakes the session: the caller, or another one that the unrestricted owner names.
fn agent_of(app: &SharedApp, who: &Caller, named: Option<&str>) -> Result<String> {
    let named = named.map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty());
    let agent = named.filter(|_| who.owner && !who.limits.any()).unwrap_or_else(|| who.agent.clone());
    if agent == "owner" {
        return Err(Error::invalid("Pass agent: the name of the agent whose mail wakes this session."));
    }
    if agent != who.agent && !agents::is_known(app, &agent)? {
        return Err(Error::not_found(format!("There is no agent named {agent}.")));
    }
    Ok(agent)
}

pub(super) fn register(app: &SharedApp, cfg: &BlockCfg, who: &Caller, a: Args) -> Result<Value> {
    let agent = agent_of(app, who, a.agent.as_deref())?;
    let mut new = Registration::read(a, agent)?;
    if let Some(slug) = &new.project {
        let slug = projects::require_visible(app, who, slug)?;
        if !who.in_scope(Some(&slug)) {
            return Err(Error::forbidden("Your key does not cover this project."));
        }
        new.project = Some(slug);
    }
    let is_saved = keys::load(app, &new.env()).is_some();
    if is_saved && !new.starts_sessions() {
        sessions::save(app, cfg, &new)?;
        audit::record(app, audit::Entry::by(who, &cfg.name, "cloud_session_register").target(address(cfg, &new)));
        return Ok(json!({"done": [done(&new)], "next": []}));
    }
    let step = ask_owner(app, cfg, &new, is_saved)?;
    audit::record(
        app,
        audit::Entry::by(who, &cfg.name, "cloud_session_register").target(address(cfg, &new)).outcome("pending", ""),
    );
    Ok(json!({
        "done": [], "next": [step],
        "after": format!("When the owner has done this, mail for {} wakes the session. Nothing has to be restarted.", new.agent),
    }))
}

fn address(cfg: &BlockCfg, r: &Registration) -> String {
    super::routines::address(&cfg.name, &r.agent)
}
fn done(r: &Registration) -> String {
    format!("Mail for {} now wakes its {} session.", r.agent, r.service.title())
}

fn pairing_name(env: &str) -> String {
    format!("{env}_CODE")
}

/// The private page for the missing credential, or for the approval alone.
fn ask_owner(app: &SharedApp, cfg: &BlockCfg, new: &Registration, is_saved: bool) -> Result<Value> {
    let (title, env, what) = (new.service.title(), new.env(), new.describe());
    let (name, label, kind, action) = match (is_saved, new.service) {
        (true, _) => {
            let name = format!("APPROVE_{}", util::sha256_hex(json!(new).to_string())[..16].to_uppercase());
            (name, format!("{what}."), Kind::Approval, "Open this link to approve it.".to_string())
        }
        (false, Bb) => {
            let action = format!(
                "On the computer that runs bb at {}, make a pairing code (Settings, Devices) and enter it on this page.",
                new.origin()
            );
            (pairing_name(&env), "bb pairing code".to_string(), Kind::Token, action)
        }
        (false, _) => {
            let action = format!("Create an API key for {title} and paste it on this page.");
            (env, format!("{title} API key for {}", new.origin()), Kind::Token, action)
        }
    };
    let then = Then { owner: cfg.name.clone(), data: json!({"register": new, "asked_at": util::now()}) };
    let (link, _) = claims::create_link(app, &what, vec![Field { name, label, kind }], then)?;
    Ok(json!({"by": "person", "do": action, "link": link}))
}

/// A page that pairs this instance again after bb refused its access.
pub(super) fn pairing_link(app: &SharedApp, cfg: &BlockCfg, r: &Registration) -> Result<String> {
    let step = ask_owner(app, cfg, r, false)?;
    Ok(step["link"].as_str().unwrap_or_default().to_string())
}

// ---- Claimed values ----

#[derive(Deserialize)]
struct Claimed {
    register: Registration,
    asked_at: f64,
}

/// `__check_claim` and `__claimed` of the pages above and of links that replace a refused credential.
pub(super) async fn claimed(app: &SharedApp, cfg: &BlockCfg, who: &Caller, tool: &str, args: &Value) -> Result<Value> {
    let is_check = tool == "__check_claim";
    if is_check {
        keys::check(&args["values"])?;
    }
    if args["data"].get("register").is_none() {
        for name in args["names"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|_| !is_check) {
            keys::clear(app, cfg, name)?;
        }
        return Ok(json!({"ok": true}));
    }
    let Claimed { register: new, asked_at } = serde_json::from_value(args["data"].clone())?;
    if sessions::saved_at(app, cfg, &new.agent)?.is_some_and(|at| at > asked_at) {
        return Err(Error::conflict("This agent registered another session in the meantime. Ask for a new link."));
    }
    let env = new.env();
    if is_check {
        if let Some(code) = args["values"][&pairing_name(&env)].as_str() {
            let access = bb::pair(app, new.url.as_deref().unwrap_or_default(), code.trim(), &new.agent).await?;
            claims::store_secret(app, &env, &access)?;
        }
        return Ok(json!({"ok": true}));
    }
    if new.service == Bb {
        // The code worked once and is worth nothing now.
        claims::delete_secret(app, &pairing_name(&env))?;
    }
    keys::clear(app, cfg, &env)?;
    sessions::save(app, cfg, &new)?;
    audit::record(app, audit::Entry::by(who, &cfg.name, "cloud_session_register").target(address(cfg, &new)));
    Ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: Value) -> Result<Registration> {
        Registration::read(serde_json::from_value(args).unwrap(), "claude".into())
    }

    #[test]
    fn every_service_knows_its_settings() {
        for good in [
            json!({"app": "devin", "account": "org-1", "session": "s"}),
            json!({"app": " Tembo ", "session": "s"}),
            json!({"app": "factory", "session": "s"}),
            json!({"app": "factory", "account": "env"}),
            json!({"app": "factory", "mention": "pc", "session": "s"}),
            json!({"app": "github-copilot", "account": "acme/web.app"}),
            json!({"app": "hoplite", "session": "s"}),
            json!({"app": "multica", "session": "s", "account": "w", "mention": "m"}),
            json!({"app": "boxes", "session": "s", "url": "https://x.example.com/a?b=c"}),
            json!({"app": "paradev", "workspace": "w", "account": "o", "provider": "claude"}),
            json!({"app": "bb", "url": "https://bb.example.com/", "workspace": "p"}),
        ] {
            read(good.clone()).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for (bad, why) in [
            (json!({"app": "x"}), "app must be one of"),
            (json!({"app": "devin", "session": "s"}), "devin needs account, session"),
            (json!({"app": "tembo", "session": "s", "url": "https://x.example.com"}), "tembo does not use url"),
            (json!({"app": "factory"}), "factory needs session, or"),
            (json!({"app": "factory", "account": "a", "mention": "b"}), "not both"),
            (json!({"app": "github-copilot", "account": "acme"}), "owner/repo"),
            (json!({"app": "github-copilot", "account": "acme/.."}), "owner/repo"),
            (json!({"app": "github-copilot", "account": "a/b", "session": "s"}), "does not use session"),
            (json!({"app": "hoplite", "session": "../x"}), "session must be an id"),
            (json!({"app": "paradev", "workspace": "w", "account": "o"}), "paradev needs session, or"),
            (json!({"app": "bb", "url": "https://bb.example.com"}), "bb needs session, or"),
            (json!({"app": "bb", "url": "https://bb.example.com?x=1", "session": "s"}), "query"),
            (json!({"app": "bb", "url": "http://bb.example.com", "session": "s"}), "https"),
            (json!({"app": "boxes", "url": "https://10.0.0.1", "session": "s"}), "public"),
        ] {
            let e = read(bad.clone()).unwrap_err();
            assert!(e.message.contains(why), "{bad}: {}", e.message);
        }
    }

    #[test]
    fn a_custom_host_has_a_credential_of_its_own() {
        let multica = |url: Option<&str>| {
            let args = json!({"app": "multica", "session": "s", "account": "w", "mention": "m", "url": url});
            read(args).unwrap().env()
        };
        assert_eq!(multica(None), "MULTICA_TOKEN");
        assert_eq!(multica(Some("https://api.multica.ai/")), "MULTICA_TOKEN");
        let own = multica(Some("https://multica.example.com"));
        assert!(own.starts_with("MULTICA_TOKEN_") && own.len() == 30);
        assert_ne!(own, multica(Some("https://multica.example.org")));
        let bb = |agent: &str| {
            let args = json!({"app": "bb", "url": "https://bb.example.com", "session": "s"});
            Registration::read(serde_json::from_value(args).unwrap(), agent.into()).unwrap().env()
        };
        assert_ne!(bb("claude"), bb("codex"));
    }
}
