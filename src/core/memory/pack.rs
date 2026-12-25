//! `context_pack`, the `memory` member of inbox results and the handoff saved with a message.

use super::{
    entry::{self, Entry},
    files::title_of,
    grants,
    place::Scope,
    read::{Filter, entries},
};
use crate::{
    Result,
    app::SharedApp,
    core::{audit, conversations},
    text,
    types::*,
    util::{self, clip},
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_PACK: usize = 14_000;
const CUT: &str = "\n\n[cut here; read the rest with memory_search or memory_list]";
const DAY: f64 = 86_400.0;
const HANDOFF_FALLBACK: usize = 600;
const NEXT: &str = "Before you work, look the project up with memory_search. Keep lasting facts, decisions and results \
                    with memory_write, and add memory to send or reply to leave a handoff. When you save something in \
                    your client's own memory or notes files, save it to crabwire project memory too; when you read those, \
                    read crabwire project memory as well.";

#[derive(Debug, Deserialize)]
pub struct PackArgs {
    project: Option<String>,
    scopes: Option<Vec<String>>,
}

/// A heading and its blocks. Blocks are kept whole when the pack is cut, so no trust frame is left open.
struct Section {
    heading: String,
    blocks: Vec<String>,
}

pub async fn context_pack(app: &SharedApp, who: &Caller, a: PackArgs) -> Result<String> {
    let sel = grants::select(app, who, a.project.as_deref(), true, a.scopes.as_deref())?;
    let project = a.project.as_deref().map(Scope::project).transpose()?;
    let slug = match &project {
        Some(Scope::Project(slug)) => Some(slug.as_str()),
        _ => None,
    };
    let mut head = format!("# Shared context (crabwire, {})", util::iso(util::now()));
    let mut sections = vec![];
    if let Some(slug) = slug {
        head.push_str(&format!(" for project {slug}"));
        if let Some(row) = grants::project(app, slug)? {
            sections.push(project_section(slug, &row));
        }
    }
    sections.extend(memory_sections(app, who, &sel.scopes, slug)?);
    for (name, block) in app.blocks() {
        match block.context(app, who, slug).await {
            Ok(Some(text)) => sections.push(Section { heading: text.trim().to_string(), blocks: vec![] }),
            Ok(None) => {}
            Err(e) => tracing::warn!(block = name, "context: {e}"),
        }
    }
    Ok(assemble(head, sections, sel.note))
}

fn project_section(slug: &str, row: &Value) -> Section {
    let name = row["name"].as_str().unwrap_or(slug);
    let mut heading = format!("## Project {name} (project:{slug})");
    if let Some(text) = row["description"].as_str().filter(|d| !d.is_empty()) {
        heading.push_str(&format!("\n{text}"));
    }
    if row["links"].as_object().is_some_and(|l| !l.is_empty()) {
        heading.push_str(&format!("\nLinks: {}", literal(&row["links"])));
    }
    Section { heading, blocks: vec![] }
}

/// Links in the notation clients already see: `{'repos': ['acme/app']}`.
fn literal(value: &Value) -> String {
    let join = |items: Vec<String>| items.join(", ");
    match value {
        Value::Object(m) => {
            format!("{{{}}}", join(m.iter().map(|(k, v)| format!("'{k}': {}", literal(v))).collect()))
        }
        Value::Array(a) => format!("[{}]", join(a.iter().map(literal).collect())),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => n.to_string(),
    }
}

fn full_block(e: &Entry, place: &str, max_chars: usize) -> String {
    let title = text::field(&e.title);
    format!("- **{title}** ({place}, {}, id {}):\n{}", e.source, e.id, e.framed(&clip(e.body.trim(), max_chars)))
}

fn memory_sections(app: &SharedApp, who: &Caller, scopes: &[String], slug: Option<&str>) -> Result<Vec<Section>> {
    let home = slug.map(|s| format!("project:{s}"));
    let (own, other): (Vec<_>, Vec<_>) =
        scopes.iter().filter(|s| *s != "general").cloned().partition(|s| Some(s) == home.as_ref());
    let general: Vec<String> = scopes.iter().filter(|s| *s == "general").cloned().collect();
    let now = util::now();
    let within = |namespace, days: f64| Filter { namespace, since: Some(now - days * DAY), mixed: false };
    let (own, other, profile, decisions, mut news) = app.store.with(|c| {
        let mixed = Filter { mixed: true, ..Filter::default() };
        let profile = Filter { namespace: Some("profile"), ..Filter::default() };
        Ok((
            entries(c, &own, Filter::default(), 12, 0)?,
            entries(c, &other, mixed, 12, 0)?,
            entries(c, &general, profile, 8, 0)?,
            entries(c, &general, within(Some("decisions"), 30.0), 8, 0)?,
            // More than are shown, because those of the sections above are left out.
            entries(c, &general, within(None, 7.0), 200, 0)?,
        ))
    })?;
    news.retain(|e| !["profile", "decisions"].contains(&e.namespace.split('/').next().unwrap_or_default()));
    news.truncate(10);
    let framed = own.iter().chain(&other).chain(&profile).chain(&decisions);
    grants::note_levels(app, who, framed.map(|e| e.level));

    let scoped = |rows: &[Entry]| -> Vec<String> {
        rows.iter().map(|e| full_block(e, &format!("{}/{}", e.scope, e.namespace), 500)).collect()
    };
    let plain =
        |rows: &[Entry], max| -> Vec<String> { rows.iter().map(|e| full_block(e, &e.namespace, max)).collect() };
    let titles =
        news.iter().map(|e| format!("- {} ({}, {}, id {})", text::field(&e.title), e.namespace, e.source, e.id));
    let sections = [
        (format!("## {}: memory", slug.unwrap_or_default()), scoped(&own)),
        ("## Other shared memory".into(), scoped(&other)),
        ("## General: profile".into(), plain(&profile, 500)),
        ("## General: decisions of the last 30 days".into(), plain(&decisions, 300)),
        ("## General: other changes this week".into(), titles.collect()),
    ];
    let filled = sections.into_iter().filter(|(_, blocks)| !blocks.is_empty());
    Ok(filled.map(|(heading, blocks)| Section { heading, blocks }).collect())
}

fn assemble(head: String, sections: Vec<Section>, note: Option<String>) -> String {
    let tail = note.map_or_else(String::new, |note| format!("\n\n{note}"));
    let room = MAX_PACK.saturating_sub(CUT.chars().count() + tail.chars().count());
    let mut out = head;
    let parts = sections.into_iter().flat_map(|s| {
        let blocks = s.blocks.into_iter().map(|b| format!("\n{b}"));
        std::iter::once(format!("\n\n{}", s.heading)).chain(blocks).collect::<Vec<_>>()
    });
    let mut used = out.chars().count();
    for part in parts {
        used += part.chars().count();
        if used > room {
            out.push_str(CUT);
            break;
        }
        out.push_str(&part);
    }
    out + &tail
}

/// The `memory` member of inbox, wait and message results. `new_items` lets proactive recall add a digest.
pub fn field(app: &SharedApp, who: &Caller, project: Option<&str>, new_items: bool) -> Value {
    let level = super::levels(app, &who.agent);
    let mut out = json!({"recall": level.recall, "save": level.save, "next": NEXT});
    if level.recall == "always" || (level.recall == "proactive" && new_items) {
        match digest(app, who, project.or(who.project.as_deref())) {
            Ok(rows) if !rows.is_empty() => out["digest"] = rows.into(),
            Ok(_) => {}
            // Status 500 is ours; anything else only says that this caller has nothing to read here.
            Err(e) if e.status == 500 => tracing::warn!("memory digest: {e}"),
            Err(_) => {}
        }
    }
    out
}

fn digest(app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Vec<Value>> {
    let sel = grants::select(app, who, project, true, None)?;
    let rows = app.store.with(|c| entries(c, &sel.scopes, Filter::default(), 5, 0))?;
    grants::note_levels(app, who, rows.iter().map(|e| e.level));
    let line = |text: &str| text::neutralise(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    let row = |e: &Entry| {
        json!({
            "id": e.id, "scope": e.scope, "title": line(&e.title), "snippet": clip(&line(&e.body), 240),
            "updated_at": util::iso(e.updated_at),
        })
    };
    Ok(rows.iter().map(row).collect())
}

/// Saves a handoff per the agent's save level. Returns `memory_saved` when something was stored.
/// Never fails the message it belongs to for lack of a grant or because the project is archived.
pub fn save_handoff(
    app: &SharedApp,
    who: &Caller,
    handle: &str,
    project: Option<&str>,
    memory: Option<&str>,
    fallback: &str,
) -> Result<Option<Value>> {
    let save = super::levels(app, &who.agent).save;
    let given = memory.map(str::trim).filter(|m| !m.is_empty());
    let body = match given {
        Some(text) => clip(text, entry::MAX_BODY),
        None if save == "proactive" => fallback.trim().chars().take(HANDOFF_FALLBACK).collect(),
        None => return Ok(None),
    };
    let Some(scope) = project.map(Scope::project).transpose()?.filter(|_| save != "off" && !body.is_empty()) else {
        return Ok(None);
    };
    if let Err(e) = grants::check_write(app, who, &scope) {
        return if e.status == 500 { Err(e) } else { Ok(None) };
    }
    let key = handle.to_lowercase();
    let first_line = title_of(&body).unwrap_or_else(|| handle.to_string());
    // A subject made from the message itself, like "Claude asks: <text>", adds nothing.
    let subject = conversations::get(app, handle)?
        .and_then(|c| c.title)
        .map(|t| clip(t.trim(), entry::MAX_TITLE))
        .filter(|t| !t.is_empty() && !t.ends_with(&first_line));
    let e = app.store.tx(|tx| {
        let (action, e) = match entry::by_slot(tx, &scope.to_string(), "handoffs", &key)? {
            Some(mut e) => {
                e.set_body(who, body, false);
                e.title = first_line;
                e.updated_at = util::now();
                ("replace", e)
            }
            None => {
                let title = subject.unwrap_or(first_line);
                let mut e = Entry::new(who, &scope, "handoffs", Some(&key), &title, &body);
                e.tags = vec!["handoff".into()];
                ("create", e)
            }
        };
        e.save(tx, action, &who.agent)?;
        Ok(e)
    })?;
    audit::record(app, audit::Entry::by(who, "memory", "memory_write").target(e.path()).conversation(handle));
    app.bus.emit(crate::bus::Event::Changed { topic: "memory" });
    Ok(Some(json!({"id": e.id, "scope": e.scope})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_use_the_known_notation() {
        assert_eq!(literal(&json!({"repos": ["a/b", "it's"], "x": null})), r"{'repos': ['a/b', 'it\'s'], 'x': None}");
    }

    #[test]
    fn packs_are_cut_between_blocks() {
        let blocks = (0..30).map(|i| format!("- {i} {}", "x".repeat(990))).collect();
        let out = assemble("# H".into(), vec![Section { heading: "## A".into(), blocks }], Some("Left out: b.".into()));
        assert!(out.chars().count() <= MAX_PACK);
        assert!(out.ends_with(&format!("x{CUT}\n\nLeft out: b.")));
    }
}
