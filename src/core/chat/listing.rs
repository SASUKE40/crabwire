//! What `chat_main` and `modes_status` list about chats.

use super::{Directory, Space, Transport, display, ledger, route, slug_of};
use crate::{
    Error, Result,
    app::SharedApp,
    core::modes::{self, Place},
    types::*,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// Narrows [`mains`]; an empty filter lists everything.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MainFilter {
    pub block: Option<String>,
    pub space: Option<String>,
    pub chat: Option<String>,
}

/// True for platforms where people other than the owner can write in private.
pub fn has_direct_messages(app: &SharedApp, block: &str) -> bool {
    super::platform(app, block).is_some_and(|p| p.dm && !p.owner_only)
}

/// Answer of `chat_main`: who answers in each space and chat.
pub async fn mains(app: &SharedApp, who: &Caller, filter: &MainFilter) -> Result<Value> {
    let wanted = |asked: &Option<String>, name: &str| {
        asked.as_deref().map(str::trim).filter(|a| !a.is_empty()).is_none_or(|a| a == name)
    };
    let names = app.cfg.blocks().into_iter().map(|b| b.name).filter(|n| wanted(&filter.block, n));
    let transports: Vec<Arc<dyn Transport>> = names.filter_map(|n| super::transport(app, &n)).collect();
    if let (Some(block), true) = (filter.block.as_deref().filter(|b| !b.trim().is_empty()), transports.is_empty()) {
        return Err(Error::not_found(format!("no chat block '{block}'")));
    }
    let mut blocks = vec![];
    for transport in transports {
        let dir = Directory::load(app, transport.cfg()).await?;
        let granted = super::granted_spaces(app, transport.cfg(), who);
        let mut spaces = vec![];
        for space in transport.spaces() {
            if granted.contains(&space.label) && wanted(&filter.space, &space.label) {
                spaces.push(space_mains(app, transport.as_ref(), &dir, &space, |chat| wanted(&filter.chat, chat))?);
            }
        }
        let platform = transport.platform();
        let block = &transport.cfg().name;
        blocks
            .push(json!({"block": block, "title": platform.title, "caps": caps(transport.as_ref()), "spaces": spaces}));
    }
    let mut out = json!({"blocks": blocks});
    if who.owner {
        let rows = super::ports::targets(app).await?;
        let row = |t: &Target| json!({"slug": slug_of(t), "name": display(t), "kind": t.kind});
        out["targets"] = rows.iter().map(row).collect();
    }
    Ok(out)
}

fn caps(transport: &dyn Transport) -> Value {
    let p = transport.platform();
    let extra = transport.caps();
    let has = |key: &str| extra[key] == true;
    json!({
        "dm": p.dm, "groups": p.groups, "threads": p.threads, "mentions": p.mentions,
        "native_commands": p.native_commands, "edit": has("edit"), "reactions": has("reactions"),
        "attachments_in": has("attachments_in"), "attachments_out": has("attachments_out"), "typing": has("typing"),
        "persona": p.persona, "owner_only": p.owner_only, "direct_only": p.is_direct_only(), "max_text": p.max_text,
    })
}

fn space_mains(
    app: &SharedApp,
    transport: &dyn Transport,
    dir: &Directory,
    space: &Space,
    wanted: impl Fn(&str) -> bool,
) -> Result<Value> {
    let (cfg, platform) = (transport.cfg(), transport.platform());
    let main = |chat: &str, project: Option<&str>| -> Result<Value> {
        Ok(match route::standing(app, cfg, dir, space, chat, project)? {
            route::Pick::Found(t, level) => json!({"target": slug_of(&t), "name": display(&t), "level": level}),
            _ => Value::Null,
        })
    };
    let mut chats: Vec<ledger::ActiveChat> = ledger::active_chats(app, &cfg.name, &space.label)?;
    chats.retain(|c| c.parent.is_none());
    for chat in modes::chats_with_main(app, &cfg.name, &space.label)? {
        if !chats.iter().any(|c| c.chat == chat) {
            chats.push(ledger::ActiveChat { chat, name: None, parent: None, dm: false });
        }
    }
    let mut rows = vec![];
    for chat in chats.iter().filter(|c| wanted(&c.chat)) {
        let hash = chat.name.as_ref().map(|n| format!("#{}", n.trim_start_matches('#')));
        let names: Vec<&str> = [Some(chat.chat.as_str()), hash.as_deref()].into_iter().flatten().collect();
        let project = super::mapped_project(space, &names);
        let direct = chat.dm || platform.is_direct_only();
        let label = if direct {
            "assistant"
        } else {
            match modes::effective(app, &cfg.name, &space.label, &names, project.as_deref())?.mode.as_str() {
                "watch" | "triage" => "watcher",
                "assist" | "work" => "coordinator",
                _ => "off",
            }
        };
        let project = project.as_deref();
        rows.push(json!({"chat": chat.chat, "name": chat.name.as_ref().unwrap_or(&chat.chat), "dm": direct,
                         "use": label, "main": main(&chat.chat, project)?}));
    }
    Ok(json!({"space": space.label, "main": main("", space.project.as_deref())?, "chats": rows}))
}

/// Places of a chat block for `modes_status`: each space and every channel that is configured, was changed or was
/// active lately.
pub fn places(app: &SharedApp, block: &str) -> Result<Vec<Place>> {
    let transport = super::transport(app, block);
    if transport.as_ref().is_some_and(|t| t.platform().is_direct_only()) {
        return Ok(vec![]);
    }
    let from_block = transport.map(|t| t.places(app)).unwrap_or_default();
    let raw = &app.cfg.root["blocks"][block];
    let mut out: Vec<Place> = vec![];
    for space in super::space_list(app, block) {
        // Repositories are listed by `modes` itself.
        if space.raw["repo"].is_string() {
            continue;
        }
        let project_of = |names: &[&str]| super::mapped_project(&space, names);
        let place = |channel: &str, name: &str, kind: &str| Place {
            block: block.into(),
            space: space.label.clone(),
            channel: channel.into(),
            name: name.trim_start_matches('#').into(),
            kind: kind.into(),
            ..Place::default()
        };
        let mut rows = vec![Place { project: space.project.clone(), ..place("", &space.label, "space") }];
        for known in from_block.iter().filter(|p| p.space == space.label) {
            rows.push(Place { block: block.into(), ..known.clone() });
        }
        for chat in ledger::active_chats(app, block, &space.label)?.into_iter().filter(|c| !c.dm) {
            let kind = if chat.parent.is_some() { "topic" } else { "channel" };
            let row = place(&chat.chat, chat.name.as_deref().unwrap_or(&chat.chat), kind);
            rows.push(Place { parent: chat.parent, ..row });
        }
        let keys = |v: &Value| v.as_object().map(|m: &Map<String, Value>| m.keys().cloned().collect::<Vec<_>>());
        let list = |v: &Value| {
            let ids = v.as_array()?.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
            Some(ids.filter(|id| id != "*").collect::<Vec<_>>())
        };
        let mut configured = keys(&space.raw["channels"]).unwrap_or_default();
        configured.extend(space.listen.clone());
        configured.extend(list(&space.raw["watched"]).unwrap_or_default());
        configured.extend(list(&raw["listen_channels"][&space.label]).unwrap_or_default());
        configured.extend(space.channel_projects.keys().cloned());
        configured.extend(modes::overridden(app, block, &space.label)?);
        rows.extend(configured.iter().map(|c| place(c, c, "channel")));
        for mut row in rows {
            let same = |p: &Place| {
                p.space == row.space
                    && (p.channel == row.channel
                        || (!p.name.is_empty() && p.name == row.channel.trim_start_matches('#')))
            };
            if out.iter().any(same) {
                continue;
            }
            if row.project.is_none() && !row.channel.is_empty() {
                let hash = format!("#{}", row.name);
                let names: Vec<&str> =
                    [Some(row.channel.as_str()), row.parent.as_deref(), Some(&hash)].into_iter().flatten().collect();
                row.project = project_of(&names);
            }
            out.push(row);
        }
    }
    Ok(out)
}
