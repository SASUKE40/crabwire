//! Settings of a chat block: `spaces`, `agents` and the other members every platform shares.

use super::Space;
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{agents, modes},
    types::Caller,
};
use regex::Regex;
use serde_json::{Map, Value};
use std::{collections::BTreeMap, sync::LazyLock};

const SPACE_KEYS: &[&str] = &[
    "owner_ids",
    "known",
    "match",
    "listen",
    "default_target",
    "project",
    "channel_projects",
    "bot_posts_per_hour",
    "command_senders",
    "mode",
    "actions",
    "channels",
];
/// Default for `parse_spaces`: numeric platform ids.
pub const NUMERIC_ID: &str = r"^-?[0-9]{1,24}$";

fn matches(cell: &'static LazyLock<Regex>, text: &str) -> bool {
    cell.is_match(text)
}

static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,39}$").unwrap());
static PROJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,47}$").unwrap());
static SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,39}$").unwrap());
static ENV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
static AVATAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}\.(png|jpe?g|gif)$").unwrap());

fn bad(path: &str, what: &str) -> Error {
    Error::invalid(format!("{path}: {what}"))
}

/// Parses `spaces` of a generic chat block, refusing unknown keys and wrong types with the offending path.
/// `extra_keys` are platform-specific keys left in `raw`.
///
/// Also checks the block's shared members (`agents`, `target_aliases`, `avatar`, `dm_mode`, `token_env`, ...).
pub fn parse_spaces(cfg: &BlockCfg, id_pattern: &str, extra_keys: &[&str]) -> Result<Vec<Space>> {
    let id = Regex::new(id_pattern).map_err(|e| Error::internal(format!("id pattern: {e}")))?;
    let root = format!("blocks.{}", cfg.name);
    let spaces = object(&cfg.raw["spaces"], &format!("{root}.spaces"))?
        .iter()
        .map(|(label, raw)| parse_space(label, raw, &format!("{root}.spaces.{label}"), &id, extra_keys))
        .collect::<Result<Vec<_>>>()?;
    check_block(cfg, &spaces, &root)?;
    Ok(spaces)
}

fn parse_space(label: &str, raw: &Value, path: &str, id: &Regex, extra_keys: &[&str]) -> Result<Space> {
    if !matches(&LABEL, label) {
        return Err(bad(path, "a label has lowercase letters, digits, '-' and '_', at most 40"));
    }
    let map = object(raw, path)?;
    if let Some(key) = map.keys().find(|k| !SPACE_KEYS.contains(&k.as_str()) && !extra_keys.contains(&k.as_str())) {
        return Err(bad(&format!("{path}.{key}"), "unknown key"));
    }
    let at = |key: &str| format!("{path}.{key}");
    let ids = |key: &str| -> Result<Vec<String>> {
        let list = match &raw[key] {
            Value::Null => return Ok(vec![]),
            Value::Array(list) => list.iter().map(scalar).collect::<Option<Vec<_>>>(),
            one => scalar(one).map(|v| vec![v]),
        };
        let list = list.ok_or_else(|| bad(&at(key), "use a list of ids"))?;
        match list.iter().find(|v| !id.is_match(v)) {
            Some(v) => Err(bad(&at(key), &format!("'{v}' is not a valid id"))),
            None => Ok(list),
        }
    };
    let text = |key: &str| match &raw[key] {
        Value::Null => Ok(None),
        Value::String(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        _ => Err(bad(&at(key), "use a non-empty text")),
    };
    let known = object(&raw["known"], &at("known"))?
        .iter()
        .map(|(user, name)| match name.as_str() {
            Some(name) if id.is_match(user) => Ok((user.clone(), name.to_string())),
            _ => Err(bad(&format!("{path}.known.{user}"), "map a user id to a name")),
        })
        .collect::<Result<_>>()?;
    let project = text("project")?;
    if project.as_deref().is_some_and(|p| !matches(&PROJECT, p)) {
        return Err(bad(&at("project"), "use a project slug"));
    }
    let bot_posts_per_hour = match &raw["bot_posts_per_hour"] {
        Value::Null => 20,
        n => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= 1)
            .ok_or_else(|| bad(&at("bot_posts_per_hour"), "use a whole number of at least 1"))?,
    };
    modes::check_config(raw, path)?;
    Ok(Space {
        label: label.to_string(),
        owner_ids: ids("owner_ids")?,
        known,
        listen: ids("listen")?,
        default_target: text("default_target")?.map(|t| t.to_lowercase()),
        project,
        channel_projects: channel_projects(&raw["channel_projects"], &at("channel_projects"), id)?,
        bot_posts_per_hour,
        command_senders: ids("command_senders")?,
        raw: if raw.is_null() { Value::Object(Map::new()) } else { raw.clone() },
    })
}

fn channel_projects(raw: &Value, path: &str, id: &Regex) -> Result<BTreeMap<String, Option<String>>> {
    let entry = |(channel, project): (&String, &Value)| {
        let path = format!("{path}.{channel}");
        if !id.is_match(channel) && !channel.starts_with('#') {
            return Err(bad(&path, "use a channel id or #name"));
        }
        let project = match project {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if matches(&PROJECT, s) => Some(s.clone()),
            _ => return Err(bad(&path, "use a project slug, or null for none")),
        };
        Ok((channel.clone(), project))
    };
    object(raw, path)?.iter().map(entry).collect()
}

fn check_block(cfg: &BlockCfg, spaces: &[Space], root: &str) -> Result<()> {
    for (agent, labels) in object(&cfg.raw["agents"], &format!("{root}.agents"))? {
        let path = format!("{root}.agents.{agent}");
        if !agents::valid_name(agent) {
            return Err(bad(&path, "not an agent name"));
        }
        match labels {
            Value::String(all) if all == "*" => {}
            Value::Array(list) => {
                for label in list {
                    if !spaces.iter().any(|s| *label == s.label.as_str()) && !(spaces.is_empty() && label.is_string()) {
                        return Err(bad(&path, &format!("no space {label}")));
                    }
                }
            }
            _ => return Err(bad(&path, "use a list of space labels, or \"*\"")),
        }
    }
    for (slug, target) in object(&cfg.raw["target_aliases"], &format!("{root}.target_aliases"))? {
        let path = format!("{root}.target_aliases.{slug}");
        if !matches(&SLUG, slug) || slug == "captain" {
            return Err(bad(&path, "not a usable short name"));
        }
        if target.as_str().is_none_or(|t| t.trim().is_empty()) {
            return Err(bad(&path, "use a target name or address"));
        }
    }
    let check = |key: &str, ok: bool, what: &str| {
        if ok || cfg.raw[key].is_null() { Ok(()) } else { Err(bad(&format!("{root}.{key}"), what)) }
    };
    let text = |key: &str| cfg.raw[key].as_str().unwrap_or_default();
    check("avatar", matches(&AVATAR, text("avatar")), "use a png, jpg or gif file name")?;
    check("token_env", matches(&ENV, text("token_env")), "use an environment variable name")?;
    let dm = &cfg.raw["dm_mode"];
    check("dm_mode", *dm == false || dm == "off" || dm == "watch", "use watch or off")?;
    let minutes = cfg.raw["refresh_minutes"].as_f64();
    check("refresh_minutes", minutes.is_some_and(|m| m > 0.0), "use a number above 0")?;
    check("daily_cap", cfg.raw["daily_cap"].is_u64(), "use a whole number")?;
    check("connect", cfg.raw["connect"].is_boolean(), "use true or false")
}

fn object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>> {
    static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
    match value {
        Value::Null => Ok(&EMPTY),
        Value::Object(map) => Ok(map),
        _ => Err(bad(path, "use a map")),
    }
}

/// YAML reads bare ids as numbers.
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}

/// The block's settings by name.
pub fn block_cfg(app: &SharedApp, block: &str) -> Option<BlockCfg> {
    app.cfg.blocks().into_iter().find(|b| b.name == block)
}

/// Settings of a space: from the registered transport, else read leniently from the config, for blocks that keep
/// spaces under `spaces` or `workspaces`.
pub fn space_settings(app: &SharedApp, block: &str, space: &str) -> Option<Space> {
    space_list(app, block).into_iter().find(|s| s.label == space)
}

/// Every space of a block, see [`space_settings`].
pub fn space_list(app: &SharedApp, block: &str) -> Vec<Space> {
    if let Some(transport) = super::transport(app, block) {
        return transport.spaces();
    }
    let Some(cfg) = block_cfg(app, block) else { return vec![] };
    let raw = [&cfg.raw["spaces"], &cfg.raw["workspaces"]];
    let entries = raw.into_iter().filter_map(Value::as_object).flatten();
    entries.filter(|(label, _)| !label.contains('/')).map(|(label, raw)| lenient(&cfg, label, raw)).collect()
}

fn lenient(cfg: &BlockCfg, label: &str, raw: &Value) -> Space {
    let list = |v: &Value| v.as_array().into_iter().flatten().filter_map(scalar).collect::<Vec<_>>();
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let mapped = |v: &Value| -> BTreeMap<String, Option<String>> {
        v.as_object().into_iter().flatten().map(|(k, p)| (k.clone(), text(p))).collect()
    };
    let mut channel_projects = mapped(&raw["channel_projects"]);
    channel_projects.extend(mapped(&cfg.raw["channel_projects"][label]));
    Space {
        label: label.to_string(),
        owner_ids: list(&raw["owner_ids"]),
        listen: list(&raw["listen"]),
        default_target: text(&raw["default_target"]).map(|t| t.to_lowercase()),
        project: text(&cfg.raw["workspace_projects"][label]).or_else(|| text(&raw["project"])),
        channel_projects,
        bot_posts_per_hour: 20,
        command_senders: list(&raw["command_senders"]),
        raw: raw.clone(),
        ..Space::default()
    }
}

/// Project a channel is mapped to. `names` are its id, parent id and `#name`, most specific first; the first one
/// with an entry decides, and an empty entry means no project.
pub fn mapped_project(space: &Space, names: &[&str]) -> Option<String> {
    let entry = names.iter().find_map(|name| {
        let bare = name.strip_prefix('#');
        space.channel_projects.get(*name).or_else(|| space.channel_projects.get(bare?))
    });
    entry.cloned().unwrap_or_else(|| space.project.clone())
}

/// [`mapped_project`] by block and space name.
pub fn channel_project(app: &SharedApp, block: &str, space: &str, names: &[&str]) -> Option<String> {
    mapped_project(&space_settings(app, block, space)?, names)
}

/// Space labels `agent` may use in this block (`agents:` map). The owner gets all.
pub fn granted_spaces(app: &SharedApp, cfg: &BlockCfg, who: &Caller) -> Vec<String> {
    let all = || space_list(app, &cfg.name).into_iter().map(|s| s.label);
    if who.owner {
        return all().collect();
    }
    let grant = &cfg.raw["agents"][&who.agent];
    all().filter(|label| grants(grant, label)).collect()
}

/// Agents with a grant for a space, in config order.
pub fn granted_agents(cfg: &BlockCfg, space: &str) -> Vec<String> {
    let agents = cfg.raw["agents"].as_object().into_iter().flatten();
    agents.filter(|(_, grant)| grants(grant, space)).map(|(agent, _)| agent.clone()).collect()
}

/// A grant is `"*"`, a list of labels, or `{workspaces: {label: [...]}}`.
fn grants(grant: &Value, space: &str) -> bool {
    match grant {
        Value::String(s) => s == "*" || s == space,
        Value::Array(list) => list.iter().any(|l| l == space || l == "*"),
        Value::Object(map) => map.get("workspaces").is_some_and(|w| w.get(space).is_some()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config, types::AuthKind};
    use serde_json::json;

    fn block(raw: Value) -> BlockCfg {
        BlockCfg { name: "chat".into(), kind: "telegram".into(), raw }
    }

    #[test]
    fn reads_every_shared_key() {
        let cfg = block(json!({"agents": {"claude": ["home"], "codex": "*"}, "spaces": {"home": {
            "owner_ids": [42, "43"], "known": {"7": "Dana"}, "listen": [-100], "default_target": "Codex",
            "project": "app", "channel_projects": {"-100": null, "#ops": "ops"}, "command_senders": [7],
            "mode": false, "channels": {"-100": {"mode": "triage", "actions": ["reply"]}}, "chats": [-100]}}}));
        let s = &parse_spaces(&cfg, NUMERIC_ID, &["chats"]).unwrap()[0];
        assert_eq!((s.owner_ids.as_slice(), s.bot_posts_per_hour), (["42".to_string(), "43".into()].as_slice(), 20));
        assert_eq!(s.default_target.as_deref(), Some("codex"));
        assert_eq!(s.raw["chats"][0], -100);
        assert_eq!(mapped_project(s, &["-100", "#ops"]), None);
        assert_eq!(mapped_project(s, &["-200", "#ops"]).as_deref(), Some("ops"));
        assert_eq!(mapped_project(s, &["-200"]).as_deref(), Some("app"));
    }

    #[test]
    fn errors_name_the_path() {
        for (raw, path) in [
            (json!({"spaces": {"home": {"owner_id": []}}}), "blocks.chat.spaces.home.owner_id"),
            (json!({"spaces": {"home": {"owner_ids": ["x"]}}}), "blocks.chat.spaces.home.owner_ids"),
            (json!({"spaces": {"Home": {}}}), "blocks.chat.spaces.Home"),
            (json!({"spaces": {"home": {"bot_posts_per_hour": 0}}}), "blocks.chat.spaces.home.bot_posts_per_hour"),
            (json!({"spaces": {"home": {"mode": "loud"}}}), "blocks.chat.spaces.home.mode"),
            (json!({"spaces": {"home": {"channels": {"1": {"x": 1}}}}}), "blocks.chat.spaces.home.channels.1"),
            (json!({"spaces": {"home": {}}, "agents": {"claude": ["work"]}}), "blocks.chat.agents.claude"),
            (json!({"target_aliases": {"captain": "codex"}}), "blocks.chat.target_aliases.captain"),
            (json!({"avatar": "../x.png"}), "blocks.chat.avatar"),
            (json!({"spaces": []}), "blocks.chat.spaces"),
        ] {
            let e = parse_spaces(&block(raw), NUMERIC_ID, &[]).unwrap_err();
            assert!(e.message.starts_with(&format!("{path}:")), "{} should name {path}", e.message);
        }
    }

    #[tokio::test]
    async fn grants_by_agent() {
        let raw = json!({"use": "telegram", "agents": {"claude": ["a"], "codex": "*"}, "spaces": {"a": {}, "b": {}}});
        let app = App::for_tests(test_config(json!({"blocks": {"chat": raw}})));
        let cfg = block_cfg(&app, "chat").unwrap();
        let mut who = Caller { owner: false, agent: "claude".into(), auth: AuthKind::Key, ..Caller::system("mcp") };
        assert_eq!(granted_spaces(&app, &cfg, &who), ["a"]);
        who.agent = "grok".into();
        assert!(granted_spaces(&app, &cfg, &who).is_empty());
        assert_eq!(granted_spaces(&app, &cfg, &Caller::system("mcp")), ["a", "b"]);
        assert_eq!(granted_agents(&cfg, "b"), ["codex"]);
    }
}
