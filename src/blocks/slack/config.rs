//! Settings of `blocks.slack` (docs/spec/31-chat.md B1), checked as a whole at startup.

use super::{api, persona::PersonaDef};
use crate::{
    Error, Result,
    config::BlockCfg,
    core::{agents, chat::Space, modes},
};
use regex::Regex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::LazyLock,
};

macro_rules! patterns {
    ($($name:ident = $pattern:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());)*
    };
}

patterns! {
    LABEL = r"^[a-z0-9][a-z0-9_-]{0,31}$";
    TEAM = r"^[TE][A-Z0-9]{2,}$";
    APP = r"^A[0-9A-Z]{6,}$";
    USER = r"^[UW][A-Z0-9]{2,}$";
    BOT = r"^[UWB][A-Z0-9]{2,}$";
    CHANNEL = r"^[CGD][A-Z0-9]{6,}$";
    TS = r"^[0-9]{1,12}\.[0-9]{1,9}$";
    ENV = r"^[A-Za-z_][A-Za-z0-9_]*$";
    PROJECT = r"^[a-z0-9][a-z0-9-]{0,47}$";
    SLUG = r"^[a-z0-9][a-z0-9-]{0,39}$";
    PERSONA = r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$";
    PICTURE = r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,79}\.(png|jpe?g|gif|webp)$";
    EMOJI = r"^:[a-z0-9_+-]+:$";
    REACTION = r"^[a-z0-9_+'-]{1,100}(::skin-tone-[2-6])?$";
    HEADER = r"^[A-Za-z0-9!#$%&'*+.^_`|~-]+$";
}

pub fn is_user_id(text: &str) -> bool {
    USER.is_match(text)
}
pub fn is_channel_id(text: &str) -> bool {
    CHANNEL.is_match(text)
}
/// A Slack message timestamp.
pub fn is_ts(text: &str) -> bool {
    TS.is_match(text)
}
pub fn is_picture(text: &str) -> bool {
    PICTURE.is_match(text) && !text.contains("..")
}
pub fn is_reaction(text: &str) -> bool {
    REACTION.is_match(text)
}

fn bad(path: &str, what: impl std::fmt::Display) -> Error {
    Error::invalid(format!("{path}: {what}"))
}

/// Reads a section. Nulls count as absent; unknown members and wrong types are refused.
fn section<T: DeserializeOwned>(raw: &Value, path: &str) -> Result<T> {
    let mut map = match raw {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => return Err(bad(path, "use a map")),
    };
    map.retain(|_, v| !v.is_null());
    serde_json::from_value(map.into()).map_err(|e| bad(path, e))
}

fn check(ok: bool, path: &str, what: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(bad(path, what)) }
}

fn all(list: &[String], pattern: &Regex, path: &str, what: &str) -> Result<()> {
    match list.iter().find(|v| !pattern.is_match(v)) {
        Some(v) => Err(bad(path, format!("'{v}' is not {what}"))),
        None => Ok(()),
    }
}

pub fn is_https(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some() && u.username().is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    Bot,
    User,
}

impl Identity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bot => "bot",
            Self::User => "user",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Bot, Self::User].into_iter().find(|i| i.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    Free,
    Approval,
    Never,
}

impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Approval => "approval",
            Self::Never => "never",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Intake {
    Socket,
    Poll,
    None,
}

impl Intake {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Socket => "socket",
            Self::Poll => "poll",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdentity {
    token_env: String,
    write: Option<Policy>,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub token_env: String,
    pub write: Policy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultIdentity {
    pub name: Option<String>,
    pub icon_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rate {
    #[serde(default = "five")]
    count: u32,
    #[serde(default = "ten_minutes")]
    window_s: f64,
}

fn five() -> u32 {
    5
}
fn ten_minutes() -> f64 {
    600.0
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawWorkspace {
    team_id: String,
    app_id: Option<String>,
    user_only: bool,
    app_token_env: Option<String>,
    intake: Option<Intake>,
    poll_seconds: u64,
    identities: BTreeMap<String, Value>,
    default_persona: Option<String>,
    default_identity: Option<DefaultIdentity>,
    default_target: Option<String>,
    project: Option<String>,
    watched: Vec<String>,
    skip_user_ids: Vec<String>,
    owner_user_ids: Option<Vec<String>>,
    approver_user_id: Option<String>,
    known: BTreeMap<String, String>,
    command_senders: Vec<String>,
    sender_rate: Option<Value>,
    ack_reaction: Option<String>,
    bot_thread_posts_per_hour: u32,
    mode: Value,
    actions: Value,
    channels: Value,
    dm_mode: Option<String>,
    sinks: Vec<Value>,
}

impl Default for RawWorkspace {
    fn default() -> Self {
        Self {
            poll_seconds: 60,
            bot_thread_posts_per_hour: 20,
            team_id: String::new(),
            app_id: None,
            user_only: false,
            app_token_env: None,
            intake: None,
            identities: BTreeMap::new(),
            default_persona: None,
            default_identity: None,
            default_target: None,
            project: None,
            watched: vec![],
            skip_user_ids: vec![],
            owner_user_ids: None,
            approver_user_id: None,
            known: BTreeMap::new(),
            command_senders: vec![],
            sender_rate: None,
            ack_reaction: None,
            mode: Value::Null,
            actions: Value::Null,
            channels: Value::Null,
            dm_mode: None,
            sinks: vec![],
        }
    }
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub team_id: String,
    pub app_id: Option<String>,
    pub user_only: bool,
    pub app_token_env: Option<String>,
    pub intake: Intake,
    pub poll_seconds: u64,
    pub accounts: BTreeMap<Identity, Account>,
    pub default_persona: Option<String>,
    pub default_identity: Option<DefaultIdentity>,
    pub watched: Vec<String>,
    /// Channels of `listen_channels`.
    pub listen: Vec<String>,
    pub skip_user_ids: Vec<String>,
    /// The workspace's own approver; `approvals` may name one for all.
    pub approver: Option<String>,
    pub ack_reaction: Option<String>,
    pub dms_off: bool,
    pub sinks: Vec<Sink>,
    pub space: Space,
}

impl Workspace {
    pub fn label(&self) -> &str {
        &self.space.label
    }
    pub fn has_bot(&self) -> bool {
        self.accounts.contains_key(&Identity::Bot)
    }
    /// Whether something from Slack belongs here: to this team, or to a team of the organisation when `team_id` is the
    /// id of one (`E...`).
    pub fn is_meant_by(&self, payload: &Value) -> bool {
        let team = [&payload["team_id"], &payload["team"]["id"]];
        let organisation =
            [&payload["enterprise_id"], &payload["enterprise"]["id"], &payload["authorizations"][0]["enterprise_id"]];
        team.into_iter().chain(organisation).any(|id| *id == self.team_id.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SinkSignature {
    Standard,
    Stripe,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSink {
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    url: Option<String>,
    url_env: Option<String>,
    #[serde(default)]
    headers_env: BTreeMap<String, String>,
    kinds: Option<Vec<String>>,
    channels: Option<Vec<String>>,
    targets: Option<Vec<String>>,
    #[serde(default)]
    coalesce_seconds: f64,
    #[serde(default = "twenty")]
    max_batch: usize,
    signature: Option<SinkSignature>,
    secret_env: Option<String>,
    header: Option<String>,
    signature_envelope: Option<String>,
}

fn twenty() -> usize {
    20
}

#[derive(Debug, Clone)]
pub struct Sink {
    pub workspace: String,
    pub name: String,
    /// Position among the workspace's sinks with this name.
    pub ordinal: usize,
    /// True when another sink of the workspace has the same name.
    pub ambiguous: bool,
    pub url: Option<String>,
    pub url_env: Option<String>,
    pub headers_env: BTreeMap<String, String>,
    pub kinds: Option<Vec<String>>,
    pub channels: Option<Vec<String>>,
    pub targets: Option<Vec<String>>,
    pub coalesce_seconds: f64,
    pub max_batch: usize,
    pub signature: Option<SinkSignature>,
    pub secret_env: Option<String>,
    pub header: String,
    pub in_body: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Grant {
    pub persona: Option<String>,
    pub persona_by_workspace: BTreeMap<String, String>,
    pub allow_persona_override: bool,
    pub allowed_personas: Option<Vec<String>>,
    pub workspaces: BTreeMap<String, Vec<Identity>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Approvals {
    pub ttl_minutes: u32,
    pub notify_workspace: Option<String>,
    pub approver_user_id: Option<String>,
}

impl Default for Approvals {
    fn default() -> Self {
        Self { ttl_minutes: 60, notify_workspace: None, approver_user_id: None }
    }
}

const KEYS: &[&str] = &[
    "use",
    "enabled",
    "engine",
    "daily_cap",
    "dm_mode",
    "api_url",
    "workspaces",
    "agents",
    "personas",
    "avatar_dirs",
    "target_aliases",
    "workspace_projects",
    "channel_projects",
    "listen_channels",
    "approvals",
    "refresh_minutes",
    "captain_avatars",
    "public_base_url",
    "max_text_chars",
    "event_retention_days",
];
const REMOVED: &[(&str, &str)] =
    &[("api_keys", "agents"), ("access", "auth.cloudflare_access"), ("allow_from", "owner_user_ids and visibility")];

#[derive(Debug)]
pub struct Settings {
    pub api_url: String,
    pub workspaces: BTreeMap<String, Workspace>,
    pub agents: BTreeMap<String, Grant>,
    pub personas: BTreeMap<String, PersonaDef>,
    pub avatar_dirs: Vec<PathBuf>,
    pub approvals: Approvals,
    pub refresh_s: f64,
    pub captain_avatars: bool,
    /// Address that Slack can fetch pictures from.
    pub public_base: Option<String>,
    pub max_text: usize,
    pub retention_s: f64,
}

impl Settings {
    pub fn parse(cfg: &BlockCfg) -> Result<Self> {
        Parser { root: format!("blocks.{}", cfg.name), raw: &cfg.raw }.run()
    }
}

struct Parser<'a> {
    root: String,
    raw: &'a Value,
}

impl Parser<'_> {
    fn at(&self, key: &str) -> String {
        format!("{}.{key}", self.root)
    }

    fn read<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        match &self.raw[key] {
            Value::Null => Ok(T::default()),
            v => serde_json::from_value(v.clone()).map_err(|e| bad(&self.at(key), e)),
        }
    }

    fn number(&self, key: &str, default: f64, low: f64) -> Result<f64> {
        match &self.raw[key] {
            Value::Null => Ok(default),
            v => v.as_f64().filter(|n| *n >= low).ok_or_else(|| bad(&self.at(key), format!("use at least {low}"))),
        }
    }

    fn run(&self) -> Result<Settings> {
        self.check_keys()?;
        let public_base: Option<String> = self.read("public_base_url")?;
        check(public_base.as_deref().is_none_or(is_https), &self.at("public_base_url"), "use an https address")?;
        let approvals = self.approvals()?;
        let mut workspaces = BTreeMap::new();
        for (label, raw) in self.map("workspaces")? {
            workspaces.insert(label.clone(), self.workspace(&label, &raw, &approvals)?);
        }
        self.projects(&mut workspaces)?;
        self.listen(&mut workspaces)?;
        if let Some(label) = &approvals.notify_workspace
            && !workspaces.get(label).is_some_and(Workspace::has_bot)
        {
            return Err(bad(&self.at("approvals.notify_workspace"), "name a workspace with a bot"));
        }
        let personas = self.personas(public_base.is_some())?;
        for (label, w) in &workspaces {
            if let Some(id) = w.default_persona.as_ref().filter(|id| !personas.contains_key(*id)) {
                let path = format!("{}.{label}.default_persona", self.at("workspaces"));
                return Err(bad(&path, format!("there is no persona '{id}'")));
            }
        }
        self.aliases()?;
        Ok(Settings {
            api_url: self.read::<Option<String>>("api_url")?.unwrap_or_else(|| api::DEFAULT_URL.into()),
            agents: self.grants(&workspaces, &personas)?,
            workspaces,
            personas,
            avatar_dirs: self.read("avatar_dirs")?,
            approvals,
            refresh_s: self.number("refresh_minutes", 30.0, 1.0)? * 60.0,
            captain_avatars: self.read::<Option<bool>>("captain_avatars")?.unwrap_or(true),
            public_base: public_base.map(|u| u.trim_end_matches('/').to_string()),
            max_text: self.number("max_text_chars", 4000.0, 1.0)? as usize,
            retention_s: self.number("event_retention_days", 14.0, 1.0)? * 86_400.0,
        })
    }

    fn check_keys(&self) -> Result<()> {
        let Some(map) = self.raw.as_object() else {
            return check(self.raw.is_null(), &self.root, "use a map");
        };
        for key in map.keys() {
            if let Some((_, instead)) = REMOVED.iter().find(|(old, _)| old == key) {
                return Err(bad(&self.at(key), format!("this setting was removed; use {instead}")));
            }
            check(KEYS.contains(&key.as_str()), &self.at(key), "unknown key")?;
        }
        Ok(())
    }

    fn map(&self, key: &str) -> Result<BTreeMap<String, Value>> {
        self.read(key)
    }

    fn approvals(&self) -> Result<Approvals> {
        let path = self.at("approvals");
        let a: Approvals = section(&self.raw["approvals"], &path)?;
        check((1..=10_080).contains(&a.ttl_minutes), &format!("{path}.ttl_minutes"), "use 1 to 10080")?;
        let approver = a.approver_user_id.as_deref().is_none_or(is_user_id);
        check(approver, &format!("{path}.approver_user_id"), "use a Slack user id")?;
        Ok(a)
    }

    fn workspace(&self, label: &str, raw: &Value, approvals: &Approvals) -> Result<Workspace> {
        let path = format!("{}.{label}", self.at("workspaces"));
        let at = |key: &str| format!("{path}.{key}");
        check(LABEL.is_match(label), &path, "a label has lowercase letters, digits, '-' and '_', at most 32")?;
        let w: RawWorkspace = section(raw, &path)?;
        check(TEAM.is_match(&w.team_id), &at("team_id"), "use the workspace's team id, such as T0123ABCD")?;
        check(w.app_id.as_deref().is_none_or(|a| APP.is_match(a)), &at("app_id"), "use a Slack app id")?;
        check(w.app_token_env.as_deref().is_none_or(|n| ENV.is_match(n)), &at("app_token_env"), "use a variable name")?;
        let accounts = accounts(&w, &path)?;
        let has_bot = accounts.contains_key(&Identity::Bot);
        let intake = w.intake.unwrap_or(if w.app_token_env.is_some() { Intake::Socket } else { Intake::Poll });
        check(intake != Intake::Socket || w.app_token_env.is_some(), &at("intake"), "socket needs app_token_env")?;
        check(w.poll_seconds >= 10, &at("poll_seconds"), "use at least 10")?;
        check(w.bot_thread_posts_per_hour >= 1, &at("bot_thread_posts_per_hour"), "use at least 1")?;
        for channel in &w.watched {
            let ok = channel == "*" || is_channel_ref(channel);
            check(ok, &at("watched"), "use channel ids, #names or *")?;
        }
        check(has_bot || !w.watched.iter().any(|c| c == "*"), &at("watched"), "* needs a bot")?;
        check(has_bot || w.default_persona.is_none(), &at("default_persona"), "a persona needs a bot")?;
        for (key, list) in [("skip_user_ids", &w.skip_user_ids), ("command_senders", &w.command_senders)] {
            all(list, &BOT, &at(key), "a Slack user id")?;
        }
        let owners = w.owner_user_ids.clone().unwrap_or_default();
        all(&owners, &USER, &at("owner_user_ids"), "a Slack user id")?;
        let own_approver = w.approver_user_id.as_deref().is_none_or(is_user_id);
        check(own_approver, &at("approver_user_id"), "use a Slack user id")?;
        let known: Vec<String> = w.known.keys().cloned().collect();
        all(&known, &BOT, &at("known"), "a Slack user id")?;
        if let Some(rate) = &w.sender_rate {
            let rate: Rate = section(rate, &at("sender_rate"))?;
            check(rate.count >= 1 && rate.window_s > 0.0, &at("sender_rate"), "use numbers above 0")?;
        }
        let project = w.project.as_deref().is_none_or(|p| PROJECT.is_match(p));
        check(project, &at("project"), "use a project slug")?;
        if let Some(d) = &w.default_identity {
            let name = d.name.as_deref().is_none_or(super::identity::is_name);
            check(name, &at("default_identity.name"), "use 1 to 80 printable characters")?;
            check(
                d.icon_url.as_deref().is_none_or(is_https),
                &at("default_identity.icon_url"),
                "use an https address",
            )?;
        }
        let ack = w.ack_reaction.clone().map(|r| r.trim_matches(':').to_string());
        check(ack.as_deref().is_none_or(|r| r.is_empty() || is_reaction(r)), &at("ack_reaction"), "use an emoji name")?;
        let ack = ack.or_else(|| Some("eyes".into())).filter(|r| !r.is_empty() && has_bot);
        check(matches!(w.dm_mode.as_deref(), None | Some("off" | "watch")), &at("dm_mode"), "use watch or off")?;
        modes::check_config(raw, &path)?;
        let approver = w.approver_user_id.as_ref().or(approvals.approver_user_id.as_ref());
        let owner_ids = w.owner_user_ids.unwrap_or_else(|| approver.into_iter().cloned().collect());
        Ok(Workspace {
            app_id: w.app_id,
            user_only: w.user_only,
            app_token_env: w.app_token_env,
            intake,
            poll_seconds: w.poll_seconds,
            accounts,
            default_persona: w.default_persona,
            default_identity: w.default_identity,
            watched: w.watched,
            listen: vec![],
            skip_user_ids: w.skip_user_ids,
            approver: w.approver_user_id,
            ack_reaction: ack,
            dms_off: w.dm_mode.as_deref() == Some("off"),
            sinks: sinks(label, &w.sinks, &at("sinks"))?,
            space: Space {
                label: label.into(),
                owner_ids,
                known: w.known,
                default_target: w.default_target.map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()),
                project: w.project,
                bot_posts_per_hour: w.bot_thread_posts_per_hour,
                command_senders: w.command_senders,
                raw: raw.clone(),
                ..Space::default()
            },
            team_id: w.team_id,
        })
    }

    fn projects(&self, workspaces: &mut BTreeMap<String, Workspace>) -> Result<()> {
        let path = self.at("workspace_projects");
        for (label, project) in self.map("workspace_projects")? {
            let w = workspaces.get_mut(&label).ok_or_else(|| bad(&path, format!("there is no workspace '{label}'")))?;
            w.space.project = project_name(&project, &format!("{path}.{label}"))?;
        }
        let path = self.at("channel_projects");
        for (label, channels) in self.map("channel_projects")? {
            let w = workspaces.get_mut(&label).ok_or_else(|| bad(&path, format!("there is no workspace '{label}'")))?;
            let path = format!("{path}.{label}");
            let channels = channels.as_object().ok_or_else(|| bad(&path, "use a map of channel to project"))?;
            for (channel, project) in channels {
                let project = project_name(project, &format!("{path}.{channel}"))?;
                w.space.channel_projects.insert(channel.clone(), project);
            }
        }
        Ok(())
    }

    fn listen(&self, workspaces: &mut BTreeMap<String, Workspace>) -> Result<()> {
        let path = self.at("listen_channels");
        for (label, channels) in self.map("listen_channels")? {
            let w = workspaces.get_mut(&label).ok_or_else(|| bad(&path, format!("there is no workspace '{label}'")))?;
            let path = format!("{path}.{label}");
            let channels: Vec<String> = serde_json::from_value(channels).map_err(|e| bad(&path, e))?;
            check(channels.iter().all(|c| is_channel_ref(c)), &path, "use channel ids or #names; * is not allowed")?;
            w.listen = channels;
        }
        Ok(())
    }

    fn personas(&self, has_public_base: bool) -> Result<BTreeMap<String, PersonaDef>> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            name: String,
            icon_url: Option<String>,
            avatar: Option<String>,
            emoji: Option<String>,
        }
        let mut out = BTreeMap::new();
        for (id, raw) in self.map("personas")? {
            let path = format!("{}.{id}", self.at("personas"));
            check(PERSONA.is_match(&id), &path, "not a usable persona id")?;
            let p: Raw = section(&raw, &path)?;
            check(super::identity::is_name(&p.name), &format!("{path}.name"), "use 1 to 80 printable characters")?;
            check(p.icon_url.is_none() || p.avatar.is_none(), &path, "use icon_url or avatar, not both")?;
            check(p.icon_url.as_deref().is_none_or(is_https), &format!("{path}.icon_url"), "use an https address")?;
            check(p.avatar.as_deref().is_none_or(is_picture), &format!("{path}.avatar"), "use a picture's file name")?;
            check(p.avatar.is_none() || has_public_base, &format!("{path}.avatar"), "a file needs public_base_url")?;
            check(
                p.emoji.as_deref().is_none_or(|e| EMOJI.is_match(e)),
                &format!("{path}.emoji"),
                "write it as :name:",
            )?;
            let avatar = p.avatar.or_else(|| p.icon_url.is_none().then(|| format!("{id}.png")));
            let def = PersonaDef { id: id.clone(), name: p.name, icon_url: p.icon_url, avatar, emoji: p.emoji };
            out.insert(id, def);
        }
        Ok(out)
    }

    fn grants(
        &self,
        workspaces: &BTreeMap<String, Workspace>,
        personas: &BTreeMap<String, PersonaDef>,
    ) -> Result<BTreeMap<String, Grant>> {
        let mut out = BTreeMap::new();
        for (agent, raw) in self.map("agents")? {
            let path = format!("{}.{agent}", self.at("agents"));
            check(agents::valid_name(&agent), &path, "not an agent name")?;
            let grant: Grant = section(&raw, &path)?;
            for (label, identities) in &grant.workspaces {
                let w = workspaces.get(label);
                let w = w.ok_or_else(|| bad(&path, format!("there is no workspace '{label}'")))?;
                if let Some(missing) = identities.iter().find(|i| !w.accounts.contains_key(i)) {
                    return Err(bad(&path, format!("workspace '{label}' has no {} identity", missing.as_str())));
                }
            }
            if let Some(label) = grant.persona_by_workspace.keys().find(|l| !workspaces.contains_key(*l)) {
                return Err(bad(&path, format!("there is no workspace '{label}'")));
            }
            let named = grant.persona.iter().chain(grant.allowed_personas.iter().flatten());
            if let Some(id) = named.into_iter().find(|id| !personas.contains_key(*id)) {
                return Err(bad(&path, format!("there is no persona '{id}'")));
            }
            out.insert(agent, grant);
        }
        Ok(out)
    }

    fn aliases(&self) -> Result<()> {
        for (slug, target) in self.map("target_aliases")? {
            let path = format!("{}.{slug}", self.at("target_aliases"));
            check(SLUG.is_match(&slug) && slug != "captain", &path, "not a usable short name")?;
            check(target.as_str().is_some_and(|t| !t.trim().is_empty()), &path, "use a target name or address")?;
        }
        Ok(())
    }
}

fn is_channel_ref(text: &str) -> bool {
    is_channel_id(text) || (text.len() > 1 && text.starts_with('#') && !text.contains(char::is_whitespace))
}

fn project_name(value: &Value, path: &str) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) if PROJECT.is_match(s) => Ok(Some(s.clone())),
        _ => Err(bad(path, "use a project slug, or null for none")),
    }
}

fn accounts(w: &RawWorkspace, path: &str) -> Result<BTreeMap<Identity, Account>> {
    let mut out = BTreeMap::new();
    for (name, raw) in &w.identities {
        let path = format!("{path}.identities.{name}");
        let identity = Identity::parse(name).ok_or_else(|| bad(&path, "use bot or user"))?;
        let raw: RawIdentity = section(raw, &path)?;
        check(ENV.is_match(&raw.token_env), &format!("{path}.token_env"), "use a variable name")?;
        let default = if identity == Identity::Bot { Policy::Free } else { Policy::Approval };
        let write = raw.write.unwrap_or(default);
        if w.user_only {
            check(identity == Identity::User, &path, "a user_only workspace has no bot")?;
            check(write != Policy::Free, &format!("{path}.write"), "use approval or never in a user_only workspace")?;
        }
        out.insert(identity, Account { token_env: raw.token_env, write });
    }
    check(!out.is_empty(), &format!("{path}.identities"), "add a bot or a user")?;
    Ok(out)
}

fn sinks(label: &str, raws: &[Value], path: &str) -> Result<Vec<Sink>> {
    let mut out: Vec<Sink> = vec![];
    let mut taken = BTreeSet::new();
    for (index, raw) in raws.iter().enumerate() {
        let path = format!("{path}[{index}]");
        let s: RawSink = section(raw, &path)?;
        check(s.kind.as_deref().is_none_or(|k| k == "webhook"), &format!("{path}.type"), "use webhook")?;
        check(s.url.is_some() != s.url_env.is_some(), &path, "set either url or url_env")?;
        check((0.0..=600.0).contains(&s.coalesce_seconds), &format!("{path}.coalesce_seconds"), "use 0 to 600")?;
        check((1..=200).contains(&s.max_batch), &format!("{path}.max_batch"), "use 1 to 200")?;
        let kinds = s.kinds.iter().flatten().all(|k| super::intake::KINDS.contains(&k.as_str()));
        check(kinds, &format!("{path}.kinds"), "use watched, mention or dm")?;
        check(s.headers_env.keys().all(|h| HEADER.is_match(h)), &format!("{path}.headers_env"), "not a header name")?;
        check(s.headers_env.values().all(|e| ENV.is_match(e)), &format!("{path}.headers_env"), "use variable names")?;
        for (key, name) in [("url_env", &s.url_env), ("secret_env", &s.secret_env)] {
            check(name.as_deref().is_none_or(|n| ENV.is_match(n)), &format!("{path}.{key}"), "use a variable name")?;
        }
        let stripe = s.signature == Some(SinkSignature::Stripe);
        check(!stripe || s.secret_env.is_some(), &format!("{path}.secret_env"), "a stripe signature needs a secret")?;
        let header = s.header.unwrap_or_else(|| "Stripe-Signature".into());
        let usable = HEADER.is_match(&header)
            && !["content-type", "idempotency-key"].contains(&header.to_ascii_lowercase().as_str());
        check(usable, &format!("{path}.header"), "choose another header")?;
        let in_body = s.signature_envelope.as_deref();
        check(matches!(in_body, None | Some("body")), &format!("{path}.signature_envelope"), "use body")?;
        let name = s.name.unwrap_or_else(|| format!("{label}-sink{index}"));
        check(!name.trim().is_empty(), &format!("{path}.name"), "use a name")?;
        let ordinal = out.iter().filter(|o| o.name == name).count();
        if !taken.insert(name.clone()) {
            out.iter_mut().filter(|o| o.name == name).for_each(|o| o.ambiguous = true);
        }
        out.push(Sink {
            workspace: label.into(),
            ordinal,
            ambiguous: ordinal > 0,
            name,
            url: s.url,
            url_env: s.url_env,
            headers_env: s.headers_env,
            kinds: s.kinds,
            channels: s.channels,
            targets: s.targets,
            coalesce_seconds: s.coalesce_seconds,
            max_batch: s.max_batch,
            signature: s.signature,
            secret_env: s.secret_env,
            header,
            in_body: in_body.is_some(),
        });
    }
    Ok(out)
}

/// JSON Schema of the settings, for `blocks show`.
pub fn schema() -> Value {
    let map = json!({"type": "object"});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "workspaces": {"type": "object", "additionalProperties": {
                "type": "object", "required": ["team_id", "identities"],
                "properties": {
                    "team_id": {"type": "string", "pattern": TEAM.as_str()},
                    "identities": map, "intake": {"enum": ["socket", "poll", "none"]},
                    "owner_user_ids": {"type": "array", "items": {"type": "string", "pattern": USER.as_str()}},
                },
            }},
            "agents": map, "personas": map, "avatar_dirs": {"type": "array", "items": {"type": "string"}},
            "target_aliases": map, "workspace_projects": map, "channel_projects": map, "listen_channels": map,
            "approvals": map, "refresh_minutes": {"type": "number", "default": 30},
            "captain_avatars": {"type": "boolean", "default": true}, "public_base_url": {"type": "string"},
            "max_text_chars": {"type": "integer", "default": 4000},
            "event_retention_days": {"type": "number", "default": 14}, "dm_mode": {"enum": ["watch", "off"]},
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: Value) -> Result<Settings> {
        let cfg = BlockCfg { name: "slack".into(), kind: "slack".into(), raw };
        Settings::parse(&cfg)
    }

    fn with(workspace: Value) -> Value {
        let mut w = json!({"team_id": "T123", "identities": {"bot": {"token_env": "SLACK_BOT_TOKEN"}}});
        w.as_object_mut().unwrap().extend(workspace.as_object().unwrap().clone());
        json!({"workspaces": {"acme": w}})
    }

    #[test]
    fn defaults_of_a_workspace() {
        let s = parse(with(json!({"approver_user_id": "UOWNER", "app_token_env": "SLACK_APP_TOKEN"}))).unwrap();
        let w = &s.workspaces["acme"];
        assert_eq!((w.intake, w.poll_seconds, w.space.bot_posts_per_hour), (Intake::Socket, 60, 20));
        assert_eq!((w.ack_reaction.as_deref(), w.space.owner_ids[0].as_str()), (Some("eyes"), "UOWNER"));
        assert_eq!(w.accounts[&Identity::Bot].write, Policy::Free);
        assert_eq!(parse(with(json!({}))).unwrap().workspaces["acme"].intake, Intake::Poll);
        assert!(parse(Value::Null).unwrap().workspaces.is_empty());
        assert!(parse(json!({"engine": false})).unwrap().workspaces.is_empty());
    }

    #[test]
    fn mistakes_name_their_place() {
        let merge = |mut base: Value, more: Value| {
            base.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            base
        };
        let acme = "blocks.slack.workspaces.acme";
        let user = json!({"user_only": true, "identities": {"user": {"token_env": "T", "write": "free"}}});
        for (raw, part) in [
            (json!({"api_keys": {}}), "use agents".to_string()),
            (json!({"access": {}}), "use auth.cloudflare_access".into()),
            (json!({"colour": 1}), "blocks.slack.colour".into()),
            (with(json!({"team_id": "X1"})), format!("{acme}.team_id")),
            (with(json!({"intake": "socket"})), format!("{acme}.intake")),
            (with(json!({"poll_seconds": 9})), format!("{acme}.poll_seconds")),
            (with(json!({"identities": {"robot": {"token_env": "T"}}})), format!("{acme}.identities.robot")),
            (with(json!({"identities": {}})), format!("{acme}.identities")),
            (with(json!({"user_only": true})), "no bot".into()),
            (with(user), format!("{acme}.identities.user.write")),
            (with(json!({"watched": ["general"]})), format!("{acme}.watched")),
            (with(json!({"mode": "loud"})), format!("{acme}.mode")),
            (with(json!({"colour": 1})), "colour".into()),
            (with(json!({"default_persona": "ghost"})), "no persona 'ghost'".into()),
            (with(json!({"sinks": [{}]})), format!("{acme}.sinks[0]")),
            (with(json!({"sinks": [{"url": "https://x.example", "signature": "stripe"}]})), "secret".into()),
            (merge(with(json!({})), json!({"listen_channels": {"acme": ["*"]}})), "* is not allowed".into()),
            (merge(with(json!({})), json!({"listen_channels": {"other": []}})), "no workspace 'other'".into()),
            (
                merge(with(json!({})), json!({"agents": {"claude": {"workspaces": {"acme": ["user"]}}}})),
                "no user".into(),
            ),
            (merge(with(json!({})), json!({"agents": {"claude": {"persona": "ghost"}}})), "no persona".into()),
            (merge(with(json!({})), json!({"approvals": {"ttl_minutes": 0}})), "ttl_minutes".into()),
            (json!({"approvals": {"notify_workspace": "acme"}}), "notify_workspace".into()),
            (json!({"personas": {"p": {"name": "P", "avatar": "p.png"}}}), "public_base_url".into()),
        ] {
            let e = parse(raw.clone()).unwrap_err();
            assert!(e.message.contains(&part), "{raw}: '{}' should contain '{part}'", e.message);
        }
    }

    #[test]
    fn a_later_persona_may_be_named_per_workspace() {
        let mut raw = with(json!({}));
        raw["agents"] = json!({"claude": {"persona_by_workspace": {"acme": "captain-later"}}});
        assert!(parse(raw).is_ok());
    }

    #[test]
    fn a_channel_id_and_its_name_keep_their_own_projects() {
        let mut raw = with(json!({"project": "app"}));
        raw["channel_projects"] = json!({"acme": {"C1234567": null, "ops": "ops"}});
        let space = parse(raw).unwrap().workspaces["acme"].space.clone();
        let project = |names: &[&str]| crate::core::chat::mapped_project(&space, names);
        assert_eq!(project(&["C1234567", "#ops"]), None);
        assert_eq!(project(&["C7654321", "#ops"]).as_deref(), Some("ops"));
        assert_eq!(project(&["C7654321", "#misc"]).as_deref(), Some("app"));
    }
}
