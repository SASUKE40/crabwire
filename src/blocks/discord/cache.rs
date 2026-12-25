//! What the gateway told us about the bot, its servers and their channels.

use crate::util;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// A Discord id: digits of a number from 1 to 2^64-1.
pub fn is_id(text: &str) -> bool {
    !text.starts_with(['0', '+']) && text.parse::<u64>().is_ok()
}

/// An id member of an object.
pub fn id_at(object: &Value, key: &str) -> Option<String> {
    object[key].as_str().filter(|id| is_id(id)).map(str::to_string)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bot {
    pub id: String,
    pub name: String,
    pub application_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Guild {
    pub id: String,
    pub name: String,
    /// Unknown until Discord described the server.
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub id: String,
    pub guild: Option<String>,
    pub name: String,
    pub kind: u64,
    /// Channel of a thread, category of another channel.
    pub parent: Option<String>,
    /// Who started a thread.
    pub owner: Option<String>,
}

impl Channel {
    pub fn read(raw: &Value, guild: Option<&str>) -> Option<Self> {
        Some(Self {
            id: id_at(raw, "id")?,
            guild: id_at(raw, "guild_id").or(guild.map(str::to_string)),
            name: raw["name"].as_str().unwrap_or_default().into(),
            kind: raw["type"].as_u64()?,
            parent: id_at(raw, "parent_id"),
            owner: id_at(raw, "owner_id"),
        })
    }
    pub fn is_thread(&self) -> bool {
        matches!(self.kind, 10..=12)
    }
    pub fn is_dm(&self) -> bool {
        matches!(self.kind, 1 | 3)
    }
    pub fn is_forum(&self) -> bool {
        matches!(self.kind, 15 | 16)
    }
    /// Text and announcement channels: a message there can start a thread.
    pub fn starts_threads(&self) -> bool {
        matches!(self.kind, 0 | 5)
    }
    /// False for categories, stages and the like.
    pub fn takes_messages(&self) -> bool {
        self.starts_threads() || self.is_forum()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Webhook {
    pub id: String,
    pub token: String,
}

#[derive(Default)]
pub struct Cache {
    pub bot: Option<Bot>,
    pub guilds: BTreeMap<String, Guild>,
    pub channels: HashMap<String, Channel>,
    /// The webhook we post through, by channel.
    pub webhooks: HashMap<String, Webhook>,
    /// Last news about servers and channels.
    pub updated_at: Option<f64>,
}

impl Cache {
    /// Starts over with what READY says. Servers are described one by one afterwards.
    pub fn ready(&mut self, raw: &Value) {
        let user = &raw["user"];
        let name = [&user["global_name"], &user["username"]].into_iter().find_map(Value::as_str).unwrap_or_default();
        let bot =
            id_at(user, "id").map(|id| Bot { id, name: name.into(), application_id: id_at(&raw["application"], "id") });
        let guilds = raw["guilds"].as_array().into_iter().flatten().filter_map(|g| id_at(g, "id"));
        let guilds = guilds.map(|id| (id.clone(), Guild { id, name: String::new(), owner: None })).collect();
        *self = Self { bot, guilds, updated_at: Some(util::now()), ..Self::default() };
    }

    /// Applies a GUILD_, CHANNEL_ or THREAD_ event. False for any other.
    pub fn apply(&mut self, event: &str, raw: &Value) -> bool {
        match event {
            "GUILD_CREATE" | "GUILD_UPDATE" => self.guild(raw),
            // An outage: the bot is still a member.
            "GUILD_DELETE" if raw["unavailable"] == true => {}
            "GUILD_DELETE" => {
                if let Some(id) = id_at(raw, "id") {
                    self.guilds.remove(&id);
                    self.drop_channels(|c| c.guild.as_ref() == Some(&id));
                }
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => self.put(raw, None),
            "CHANNEL_DELETE" | "THREAD_DELETE" => {
                if let Some(id) = id_at(raw, "id") {
                    self.drop_channels(|c| c.id == id || (c.is_thread() && c.parent.as_ref() == Some(&id)));
                }
            }
            "THREAD_LIST_SYNC" => {
                let Some(guild) = id_at(raw, "guild_id") else { return true };
                let parents = raw["channel_ids"].as_array();
                let synced = |c: &Channel| {
                    parents.is_none_or(|p| p.iter().any(|id| c.parent.as_deref() == id.as_str()))
                        && c.guild.as_ref() == Some(&guild)
                };
                self.drop_channels(|c| c.is_thread() && synced(c));
                self.put_all(&raw["threads"], &guild);
            }
            _ => return false,
        }
        self.updated_at = Some(util::now());
        true
    }

    fn guild(&mut self, raw: &Value) {
        let Some(id) = id_at(raw, "id") else { return };
        let Some(owner) = id_at(raw, "owner_id") else { return };
        let name = raw["name"].as_str().unwrap_or_default().into();
        self.guilds.insert(id.clone(), Guild { id: id.clone(), name, owner: Some(owner) });
        if raw["channels"].is_array() {
            self.drop_channels(|c| c.guild.as_ref() == Some(&id));
            self.put_all(&raw["channels"], &id);
            self.put_all(&raw["threads"], &id);
        }
    }

    fn put_all(&mut self, list: &Value, guild: &str) {
        list.as_array().into_iter().flatten().for_each(|raw| self.put(raw, Some(guild)));
    }

    fn put(&mut self, raw: &Value, guild: Option<&str>) {
        if let Some(channel) = Channel::read(raw, guild) {
            self.channels.insert(channel.id.clone(), channel);
        }
    }

    fn drop_channels(&mut self, gone: impl Fn(&Channel) -> bool) {
        let ids: Vec<String> = self.channels.values().filter(|c| gone(c)).map(|c| c.id.clone()).collect();
        for id in ids {
            self.channels.remove(&id);
            self.webhooks.remove(&id);
        }
    }

    /// Channels of a server without its threads, by name.
    pub fn channels_of(&self, guild: &str) -> Vec<Channel> {
        let own = |c: &&Channel| c.guild.as_deref() == Some(guild) && !c.is_thread();
        let mut out: Vec<Channel> = self.channels.values().filter(own).cloned().collect();
        out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids() {
        for ok in ["1", "18446744073709551615"] {
            assert!(is_id(ok), "{ok}");
        }
        for bad in ["", "0", "01", "+1", "-1", "1a", "18446744073709551616"] {
            assert!(!is_id(bad), "{bad}");
        }
    }

    #[test]
    fn an_outage_keeps_the_server() {
        let mut cache = Cache::default();
        cache.ready(
            &json!({"user": {"id": "9", "username": "bot"}, "application": {"id": "8"}, "guilds": [{"id": "1"}]}),
        );
        cache.apply(
            "GUILD_CREATE",
            &json!({"id": "1", "name": "Acme", "owner_id": "5", "channels": [{"id": "2", "type": 0, "name": "dev"}],
                    "threads": [{"id": "3", "type": 11, "parent_id": "2", "name": "t"}]}),
        );
        assert_eq!(cache.channels["2"].guild.as_deref(), Some("1"));
        cache.apply("GUILD_DELETE", &json!({"id": "1", "unavailable": true}));
        assert_eq!((cache.guilds.len(), cache.channels.len()), (1, 2));
        cache.apply("THREAD_LIST_SYNC", &json!({"guild_id": "1", "channel_ids": ["4"], "threads": []}));
        assert_eq!(cache.channels.len(), 2);
        cache.apply(
            "THREAD_LIST_SYNC",
            &json!({"guild_id": "1", "threads": [{"id": "6", "type": 11, "parent_id": "2"}]}),
        );
        assert!(cache.channels.contains_key("6") && !cache.channels.contains_key("3"));
        cache.apply("CHANNEL_DELETE", &json!({"id": "2"}));
        assert!(cache.channels.is_empty());
        cache.apply("GUILD_DELETE", &json!({"id": "1"}));
        assert!(cache.guilds.is_empty());
        assert!(!cache.apply("TYPING_START", &json!({})));
    }
}
