//! Slash commands: registration, suggestions for the agent's name, and private answers.

use super::{cache::id_at, inbound::Place, outbound::author_name, *};
use crate::core::chat::{Directory, Message, display, ports, slug_of};

const COMMAND: u64 = 2;
const AUTOCOMPLETE: u64 = 4;
const ANSWER: u64 = 4;
const CHOICES: u64 = 8;
/// Only the person who asked sees the answer.
const EPHEMERAL: u64 = 64;
const MAX_CHOICES: usize = 25;
const MAX_CHOICE: usize = 100;

fn commands() -> [Value; 3] {
    let command = |name: &str, description: &str| json!({"type": 1, "name": name, "description": description, "integration_types": [0], "contexts": [0, 1]});
    let mut select = command("use", "Choose the agent that answers here");
    select["options"] = json!([{"type": 3, "name": "agent", "description": "Name of the agent, or default",
                                "required": true, "autocomplete": true}]);
    [select, command("who", "Show who answers here"), command("agents", "List the agents that can answer")]
}

fn valid_token(token: &str) -> bool {
    (1..=512).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// `default` and the names that fit what was typed so far.
fn choices(names: impl Iterator<Item = (String, String)>, typed: &str) -> Vec<Value> {
    let typed = typed.trim().to_lowercase();
    let cut = |s: &str| s.chars().take(MAX_CHOICE).collect::<String>();
    let mut out: Vec<Value> = vec![];
    for (name, slug) in std::iter::once(("default".into(), "default".into())).chain(names) {
        let fits = slug == "default" || [&name, &slug].iter().any(|s| s.to_lowercase().contains(&typed));
        let value = cut(&slug);
        if fits && !value.is_empty() && !out.iter().any(|c| c["value"] == value.as_str()) {
            out.push(json!({"name": cut(&name), "value": value}));
        }
    }
    out.truncate(MAX_CHOICES);
    out
}

impl Discord {
    pub(super) async fn register_commands(&self, app: &SharedApp) {
        let Some(application) = self.application_id() else { return };
        for command in commands() {
            let path = format!("/applications/{application}/commands");
            if let Err(e) = self.call(app, Method::POST, &path, Some(&command)).await {
                tracing::warn!(block = self.cfg.name, "command not registered: {}", Error::from(e));
            }
        }
    }

    /// INTERACTION_CREATE. An error means that it may work on another attempt.
    pub(super) async fn interaction(self: &Arc<Self>, app: &SharedApp, raw: &Value) -> Result<()> {
        let token = raw["token"].as_str().filter(|t| valid_token(t));
        let kind = raw["type"].as_u64().unwrap_or_default();
        let (Some(id), Some(token), Some(at)) = (id_at(raw, "id"), token, id_at(raw, "channel_id")) else {
            return Ok(());
        };
        let person = if raw["member"]["user"].is_object() { &raw["member"]["user"] } else { &raw["user"] };
        let Some(user) = id_at(person, "id") else { return Ok(()) };
        if !matches!(kind, COMMAND | AUTOCOMPLETE) {
            return Ok(());
        }
        // The event describes its channel, which spares a request within the three seconds Discord waits.
        if let Some(channel) = Channel::read(&raw["channel"], raw["guild_id"].as_str()).filter(|c| c.id == at) {
            lock(&self.cache).channels.entry(at.clone()).or_insert(channel);
        }
        let user_name = author_name(&json!({"author": person, "member": raw["member"]}));
        let is_bot = person["bot"] == true;
        let sender = (!is_bot).then_some((user.as_str(), user_name.as_str()));
        let place = self.place(app, &at, raw["guild_id"].as_str(), sender).await?;
        let body = if kind == AUTOCOMPLETE {
            let choices = match &place {
                Some(place) if !is_bot => self.suggest(app, place, &user, raw).await?,
                _ => vec![],
            };
            json!({"type": CHOICES, "data": {"choices": choices}})
        } else {
            let text = match place {
                Some(place) => self.command(app, place, id.clone(), (user, user_name, is_bot), raw).await?,
                None => "This place is not connected yet. The owner has to assign it to a space.".into(),
            };
            let text = outbound::split(&text).into_iter().next().unwrap_or_else(|| "Done.".into());
            json!({"type": ANSWER, "data": {"content": text, "flags": EPHEMERAL, "allowed_mentions": {"parse": []}}})
        };
        let path = format!("/interactions/{id}/{token}/callback");
        // The command is done; a late answer cannot be given again.
        if let Err(e) = self.rest.call(&app.net.api, Method::POST, &path, None, Some(&body)).await {
            tracing::warn!(block = self.cfg.name, "command not answered: {}", Error::from(e));
        }
        Ok(())
    }

    async fn command(
        &self,
        app: &SharedApp,
        place: Place,
        id: String,
        (user, user_name, is_bot): (String, String, bool),
        raw: &Value,
    ) -> Result<String> {
        let name = raw["data"]["name"].as_str().unwrap_or_default();
        let text = match name {
            "use" => format!("use {}", raw["data"]["options"][0]["value"].as_str().unwrap_or_default()),
            name => name.to_string(),
        };
        let message = Message {
            block: self.cfg.name.clone(),
            space: place.space.label.clone(),
            channel: place.channel.id.clone(),
            channel_name: Some(place.channel.name.clone()).filter(|n| !n.is_empty()),
            thread: place.thread,
            message_id: id,
            user,
            user_name,
            is_bot,
            text,
            chat_kind: if place.dm { "dm" } else { "mention" }.into(),
            addressed: true,
            at: crate::util::now(),
            native_command: true,
            ..Message::default()
        };
        let outcome = chat::handle(app, &self.platform(), &place.space, message).await?;
        Ok(outcome.notice.unwrap_or_else(|| "That command does nothing here.".into()))
    }

    /// Agents to choose from, for people who may choose.
    async fn suggest(&self, app: &SharedApp, place: &Place, user: &str, raw: &Value) -> Result<Vec<Value>> {
        let space = &place.space;
        let owner = space.owner_ids.iter().any(|o| o == user);
        if !owner && !space.command_senders.iter().any(|s| s == user) {
            return Ok(vec![]);
        }
        let options = raw["data"]["options"].as_array();
        let typed = options.into_iter().flatten().find(|o| o["focused"] == true).and_then(|o| o["value"].as_str());
        let sender = Sender {
            id: format!("{}:{user}", self.cfg.kind),
            name: String::new(),
            block: self.cfg.name.clone(),
            space: space.label.clone(),
            place: String::new(),
            trust: if owner { Trust::Owner } else { Trust::External },
            is_bot: false,
        };
        let mut names = vec![];
        for target in Directory::load(app, &self.cfg).await?.rows {
            let rules: Vec<String> = target.slugs.iter().map(|s| format!("target:{s}")).collect();
            if target.id != "owner" && (owner || ports::allows(app, &sender, &rules)?) {
                names.push((display(&target), slug_of(&target)));
            }
        }
        Ok(choices(names.into_iter(), typed.unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_definitions() {
        let [select, who, agents] = commands();
        assert_eq!((&who["name"], &agents["name"]), (&json!("who"), &json!("agents")));
        assert_eq!(who["contexts"], json!([0, 1]));
        assert_eq!(select["integration_types"], json!([0]));
        let option = &select["options"][0];
        assert_eq!(
            (&option["name"], &option["type"], &option["autocomplete"]),
            (&json!("agent"), &json!(3), &json!(true))
        );
    }

    #[test]
    fn choices_are_few_and_short() {
        let many = |n: usize| (0..n).map(|i| (format!("Agent {i}"), format!("agent-{i}")));
        let all = choices(many(40), "");
        assert_eq!((all.len(), &all[0]["value"]), (25, &json!("default")));
        let some = choices(many(40), " AGENT-3");
        assert_eq!((some.len(), &some[1]["value"]), (12, &json!("agent-3")));
        let long = choices(std::iter::once(("é".repeat(150), "x".repeat(150))), "");
        assert_eq!(long[1]["name"].as_str().unwrap().chars().count(), 100);
        assert_eq!(long[1]["value"].as_str().unwrap().len(), 100);
    }

    #[test]
    fn interaction_tokens() {
        assert!(valid_token("aW50.x_-9") && valid_token(&"a".repeat(512)));
        for bad in ["", "a/b", "a b", "a?b", &"a".repeat(513)] {
            assert!(!valid_token(bad));
        }
    }
}
