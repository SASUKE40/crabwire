//! Settings of a Discord block.

use super::cache::is_id;
use crate::{
    Result,
    config::{self, BlockCfg},
    core::chat::{self, Space},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use url::Url;

const ID: &str = r"^[1-9][0-9]{0,19}$";
const EYES: &str = "\u{1F440}";

pub struct Settings {
    pub spaces: Vec<Space>,
    /// Guild id to space label.
    pub guilds: BTreeMap<String, String>,
    pub application_id: Option<String>,
    /// Label of the space that takes direct messages.
    pub dm_space: String,
    pub threads: bool,
    pub personas: bool,
    pub message_content: bool,
    pub ack_reaction: Option<String>,
    /// Another REST address, for tests.
    pub api: Option<Url>,
}

impl Settings {
    /// Without any space there is one called `default`, which binds to the owner's server by itself.
    pub fn read(cfg: &BlockCfg) -> Result<Self> {
        let root = format!("blocks.{}", cfg.name);
        let bad = |key: &str, what: &str| config::error(format!("{root}.{key}: {what}"));
        let flag = |key: &str| match &cfg.raw[key] {
            Value::Null => Ok(true),
            Value::Bool(on) => Ok(*on),
            _ => Err(bad(key, "use true or false")),
        };
        let text = |key: &str| match &cfg.raw[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.trim().to_string())),
            _ => Err(bad(key, "use text")),
        };

        let mut spaces = chat::parse_spaces(cfg, ID, &["guild_id"])?;
        if spaces.is_empty() {
            let cfg = BlockCfg { raw: json!({"spaces": {"default": {}}}), ..cfg.clone() };
            spaces = chat::parse_spaces(&cfg, ID, &[])?;
        }
        let mut guilds = BTreeMap::new();
        for space in &spaces {
            let at = |key: &str| format!("spaces.{}.{key}", space.label);
            for (key, ids) in [
                ("owner_ids", &space.owner_ids),
                ("listen", &space.listen),
                ("command_senders", &space.command_senders),
            ] {
                if let Some(id) = ids.iter().find(|id| !is_id(id)) {
                    return Err(bad(&at(key), &format!("'{id}' is not a Discord id")));
                }
            }
            if space.raw["guild_id"].is_null() {
                continue;
            }
            let guild = id(&space.raw["guild_id"]).ok_or_else(|| bad(&at("guild_id"), "use the server's id"))?;
            if let Some(other) = guilds.insert(guild, space.label.clone()) {
                return Err(bad(&at("guild_id"), &format!("space {other} has the same server")));
            }
        }
        if let Some(second) = spaces.iter().filter(|s| !guilds.values().any(|l| *l == s.label)).nth(1) {
            return Err(bad(&format!("spaces.{}", second.label), "set guild_id; only one space can go without"));
        }
        let dm_space = match text("dm_space")? {
            Some(label) if spaces.iter().any(|s| s.label == label) => label,
            Some(label) => return Err(bad("dm_space", &format!("no space '{label}'"))),
            None => spaces.first().map(|s| s.label.clone()).unwrap_or_default(),
        };
        let application_id = match &cfg.raw["application_id"] {
            Value::Null => None,
            raw => Some(id(raw).ok_or_else(|| bad("application_id", "use the application's id"))?),
        };
        let ack_reaction = match cfg.raw.get("ack_reaction") {
            None => Some(EYES.to_string()),
            Some(_) => text("ack_reaction")?.filter(|e| !e.is_empty()),
        };
        let api = text("api_url")?.map(|u| Url::parse(&u).map_err(|_| bad("api_url", "use a URL"))).transpose()?;
        Ok(Self {
            guilds,
            application_id,
            dm_space,
            threads: flag("threads")?,
            personas: flag("personas")?,
            message_content: flag("message_content")?,
            ack_reaction,
            api,
            spaces,
        })
    }

    /// The space without a guild of its own.
    pub fn auto_space(&self) -> Option<&str> {
        self.spaces.iter().map(|s| s.label.as_str()).find(|l| !self.guilds.values().any(|g| g == l))
    }
}

/// YAML reads bare ids as numbers.
fn id(raw: &Value) -> Option<String> {
    let text = match raw {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    is_id(&text).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: Value) -> Result<Settings> {
        Settings::read(&BlockCfg { name: "discord".into(), kind: "discord".into(), raw })
    }

    #[test]
    fn defaults() {
        let set = read(json!({})).unwrap();
        assert_eq!((set.auto_space(), set.dm_space.as_str()), (Some("default"), "default"));
        assert!(set.threads && set.personas && set.message_content);
        assert_eq!(set.ack_reaction.as_deref(), Some("👀"));
        assert_eq!(read(json!({"ack_reaction": null})).unwrap().ack_reaction, None);
    }

    #[test]
    fn spaces_and_guilds() {
        let set = read(json!({
            "spaces": {"team": {"guild_id": 1234567890123456789_u64}, "mine": {"owner_ids": ["42"]}},
            "dm_space": "mine", "application_id": "77", "threads": false,
        }))
        .unwrap();
        assert_eq!(set.guilds, BTreeMap::from([("1234567890123456789".into(), "team".into())]));
        assert_eq!((set.auto_space(), set.dm_space.as_str(), set.threads), (Some("mine"), "mine", false));
    }

    #[test]
    fn errors_name_the_path() {
        for (raw, path) in [
            (json!({"spaces": {"a": {"guild_id": "0123"}}}), "blocks.discord.spaces.a.guild_id"),
            (json!({"spaces": {"a": {"guild_id": "18446744073709551616"}}}), "blocks.discord.spaces.a.guild_id"),
            (json!({"spaces": {"a": {"guild_id": 5}, "b": {"guild_id": "5"}}}), "blocks.discord.spaces.b.guild_id"),
            (json!({"spaces": {"a": {}, "b": {}}}), "blocks.discord.spaces.b"),
            (json!({"spaces": {"a": {"owner_ids": ["99999999999999999999"]}}}), "blocks.discord.spaces.a.owner_ids"),
            (json!({"dm_space": "x"}), "blocks.discord.dm_space"),
            (json!({"application_id": "x"}), "blocks.discord.application_id"),
            (json!({"threads": "yes"}), "blocks.discord.threads"),
        ] {
            let e = read(raw).err().unwrap();
            assert!(e.message.starts_with(&format!("{path}:")), "{} should name {path}", e.message);
        }
    }
}
