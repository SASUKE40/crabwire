//! Who a bot post speaks as, and the name and picture Slack is given for it.

use super::{
    Slack,
    config::{Workspace, is_https},
    identity::Saved,
    pictures::{DEFAULT_COLOUR, NEUTRAL},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::chat::{self, Directory},
    types::*,
    util,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const FORCED_NAME: &str = "crabwire";
const PLUG: &str = ":electric_plug:";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonaDef {
    pub id: String,
    pub name: String,
    pub icon_url: Option<String>,
    /// File name of a picture.
    pub avatar: Option<String>,
    pub emoji: Option<String>,
}

/// Persona wishes of one post.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wish<'a> {
    pub agent: &'a str,
    /// Persona named in the call.
    pub named: &'a str,
    /// Target of the thread the post goes to.
    pub thread_target: Option<&'a str>,
}

impl Slack {
    /// The persona a target brings along.
    fn persona_of(&self, target: &Target) -> PersonaDef {
        let own = target.persona.as_ref().unwrap_or(&Value::Null);
        let text = |key: &str| own[key].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let slug = chat::slug_of(target);
        let id = text("id").unwrap_or_else(|| slug.clone());
        let name = util::clip(&text("name").unwrap_or_else(|| chat::display(target)), 80);
        let url = target.avatar_url.clone().or_else(|| text("icon_url")).filter(|u| is_https(u));
        if target.kind == "captain" {
            let icon_url = url.filter(|_| self.set.captain_avatars);
            let file = format!("captain-{}.png", util::slugify(&id));
            let colour = text("color").or_else(|| text("colour")).unwrap_or_else(|| DEFAULT_COLOUR.into());
            self.pictures.draw(&file, &name, &colour);
            let avatar = icon_url.is_none().then_some(file);
            return PersonaDef { id, name, icon_url, avatar, emoji: None };
        }
        let avatar = text("avatar_file").or_else(|| Some(format!("{id}.png")));
        PersonaDef { id, name, icon_url: url, avatar, emoji: text("emoji") }
    }

    /// Personas from the settings, then those of targets; a configured one wins its id.
    pub fn personas(&self, dir: &Directory) -> BTreeMap<String, PersonaDef> {
        let mut out: BTreeMap<String, PersonaDef> = BTreeMap::new();
        for target in dir.rows.iter().filter(|t| t.kind != "project" && t.id != "owner") {
            let persona = self.persona_of(target);
            out.entry(persona.id.clone()).or_insert(persona);
        }
        out.extend(self.set.personas.clone());
        out
    }

    /// First match of the rules in B8. An unknown or forbidden wish is an error.
    pub async fn choose_persona(&self, app: &SharedApp, w: &Workspace, wish: Wish<'_>) -> Result<Option<PersonaDef>> {
        let dir = Directory::load(app, &self.cfg).await?;
        let personas = self.personas(&dir);
        let grant = self.set.agents.get(wish.agent);
        let pick = |id: &str| personas.get(id).cloned();
        if !wish.named.is_empty() {
            let list = grant.and_then(|g| g.allowed_personas.as_ref());
            let allowed = grant.is_some_and(|g| g.allow_persona_override)
                && list.is_none_or(|list| list.iter().any(|p| p == wish.named));
            if !allowed {
                return Err(Error::forbidden(format!("You may not use the persona '{}'.", wish.named)));
            }
            let unknown = || Error::not_found(format!("There is no persona '{}'. See slack_personas.", wish.named));
            return pick(wish.named).map(Some).ok_or_else(unknown);
        }
        let speaker = wish.thread_target.and_then(|t| dir.lookup(t)).filter(|t| {
            let address = t.routed_to.as_deref().unwrap_or(&t.address);
            t.kind != "agent" && self.agent_behind(app, address).as_deref() == Some(wish.agent)
        });
        if let Some(target) = speaker {
            return Ok(Some(self.persona_of(target)));
        }
        let by_grant = grant.and_then(|g| {
            let here = g.persona_by_workspace.get(w.label()).and_then(|id| pick(id));
            here.or_else(|| g.persona.as_deref().and_then(pick))
        });
        Ok(by_grant.or_else(|| pick(wish.agent)).or_else(|| w.default_persona.as_deref().and_then(pick)))
    }

    /// The persona of the target that answers through the chat layer.
    pub async fn speaker_persona(
        &self,
        app: &SharedApp,
        w: &Workspace,
        speaker: &chat::Persona,
    ) -> Result<Option<PersonaDef>> {
        let address = speaker.address.as_str();
        if let Some(agent) = address.strip_prefix("agent:") {
            return self.choose_persona(app, w, Wish { agent, ..Wish::default() }).await;
        }
        let dir = Directory::load(app, &self.cfg).await?;
        if let Some(target) = dir.lookup(address) {
            let spoken = target.routed_to.as_deref().and_then(|to| dir.lookup(to)).unwrap_or(target);
            return Ok(Some(self.persona_of(spoken)));
        }
        let gone = (!speaker.name.is_empty()).then(|| PersonaDef {
            id: speaker.slug.clone(),
            name: speaker.name.clone(),
            icon_url: speaker.avatar_url.clone().filter(|u| is_https(u)),
            avatar: None,
            emoji: None,
        });
        Ok(gone)
    }

    fn picture_url(&self, app: &SharedApp, file: &str) -> Option<String> {
        let base = self.set.public_base.as_ref()?;
        self.pictures.path(&app.cfg, file).map(|path| format!("{base}{path}"))
    }

    fn neutral(&self, app: &SharedApp) -> (&'static str, String) {
        self.picture_url(app, NEUTRAL).map_or(("icon_emoji", PLUG.into()), |url| ("icon_url", url))
    }

    /// `username` with `icon_url` or `icon_emoji` for a bot post. Empty without the scope for it.
    pub fn dress(&self, app: &SharedApp, w: &Workspace, persona: Option<&PersonaDef>) -> Result<Map<String, Value>> {
        let account = self.live(w.label())?.account(super::config::Identity::Bot);
        let Some(account) = account.filter(|a| a.customize) else { return Ok(Map::new()) };
        let (here, everywhere) = (Saved::load(app, &self.cfg.name, w.label())?, Saved::load(app, &self.cfg.name, "")?);
        let saved_name = here.name.clone().or(everywhere.name);
        let saved_icon = here.icon.clone().or(everywhere.icon).and_then(|file| self.picture_url(app, &file));
        let (name, (key, icon)) = if here.post_every_agent {
            let icon = saved_icon.map_or_else(|| self.neutral(app), |url| ("icon_url", url));
            (Some(saved_name.unwrap_or_else(|| FORCED_NAME.into())), icon)
        } else if let Some(p) = persona {
            let url = p.avatar.as_deref().and_then(|file| self.picture_url(app, file)).or_else(|| p.icon_url.clone());
            let icon = match (url, &p.emoji) {
                (Some(url), _) => ("icon_url", url),
                (None, Some(emoji)) => ("icon_emoji", emoji.clone()),
                (None, None) => self.neutral(app),
            };
            (Some(p.name.clone()), icon)
        } else {
            let default = w.default_identity.as_ref();
            let icon = saved_icon.or_else(|| default.and_then(|d| d.icon_url.clone())).map(|url| ("icon_url", url));
            let icon = icon.or_else(|| (!account.has_picture).then(|| self.neutral(app)));
            (saved_name.or_else(|| default.and_then(|d| d.name.clone())), icon.unwrap_or_default())
        };
        let mut out = Map::new();
        out.extend(name.map(|name| ("username".to_string(), name.into())));
        if !key.is_empty() {
            out.insert(key.into(), icon.into());
        }
        Ok(out)
    }

    /// Body of `slack_personas`.
    pub async fn list_personas(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        self.granted_live(who, "")?;
        let dir = Directory::load(app, &self.cfg).await?;
        // A key's target limit does not hide the agent from itself.
        let own = dir.rows.iter().find(|t| t.block == "agent" && t.id == who.agent).cloned();
        let mut dir = dir.shown_to(app, who)?;
        dir.rows.extend(own);
        let grant = self.set.agents.get(&who.agent).cloned().unwrap_or_default();
        let personas = self.personas(&dir);
        let default = grant.persona.clone().or_else(|| personas.contains_key(&who.agent).then(|| who.agent.clone()));
        let rows: Vec<Value> = personas
            .values()
            .map(|p| {
                let icon = p.avatar.as_deref().and_then(|f| self.picture_url(app, f)).or_else(|| p.icon_url.clone());
                json!({"id": p.id, "name": p.name, "icon_url": icon, "emoji": p.emoji, "avatar": p.avatar})
            })
            .collect();
        let note = match (grant.allow_persona_override, &grant.allowed_personas) {
            (false, _) => "Your posts always use your default persona.".to_string(),
            (true, None) => "You may name any of these in persona.".into(),
            (true, Some(list)) => format!("You may name these in persona: {}.", list.join(", ")),
        };
        Ok(json!({
            "default_for_agent": default, "may_choose": grant.allow_persona_override, "personas": rows, "note": note,
        }))
    }
}
