//! Adding routines: `routine_add` by the owner, and registrations that a Claude session starts and the owner completes
//! by entering the token on a private page.

use super::{
    AGENT,
    store::{self, Added, Entry, LINK_LIFE, NewProject, Registration},
    trigger_id, valid_token,
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::routines,
    config::BlockCfg,
    core::{access, audit, guide, projects},
    types::*,
    util,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_TITLE: usize = 120;
const MAX_DESCRIPTION: usize = 2000;
const MAX_OPEN: usize = 10;
const MAX_NAME: usize = 40;
const MIN_SCORE: f64 = 0.6;
const LINK_KEY: &str = "claude_project";

fn no_trigger() -> Error {
    Error::invalid("fire_url must hold the address of the routine's API trigger, or its trig_ id.")
}

fn check_name(name: Option<&str>) -> Result<Option<String>> {
    let name = name.map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty());
    match name {
        Some(n) if !routines::valid_name(&n) => {
            Err(Error::invalid("name must be 1 to 40 lowercase letters, digits or dashes."))
        }
        name => Ok(name),
    }
}

/// One line, at most `max` characters.
fn line(text: &str, max: usize) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clean.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect::<String>().trim_end().into()
}

// ---- routine_add ----

#[derive(Deserialize)]
pub(super) struct AddArgs {
    fire_url: String,
    token: String,
    project: Option<String>,
    name: Option<String>,
    primary: Option<bool>,
    #[serde(default)]
    replace: bool,
}

pub(super) fn add(app: &SharedApp, cfg: &BlockCfg, who: &Caller, a: AddArgs) -> Result<Value> {
    access::require_owner(who)?;
    if who.auth == AuthKind::Connect {
        return Err(Error::forbidden(
            "A paired agent cannot add a routine, because it would see the token. Use routine_register.",
        ));
    }
    let id = trigger_id(&a.fire_url).ok_or_else(no_trigger)?;
    let token = a.token.trim();
    if !valid_token(token) {
        return Err(Error::invalid("token must be the token of the routine's API trigger; it starts with sk-ant-."));
    }
    let project = a.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let project = project.map(|p| projects::require(app, p)).transpose()?;
    let entries = store::entries(app, cfg)?;
    let given = check_name(a.name.as_deref())?;
    let name = app.store.tx(|tx| {
        let name = match given {
            Some(name) => name,
            None => free_name(tx, cfg, &entries, &id, project.as_deref(), None)?,
        };
        let new = Added {
            name: &name,
            routine_id: &id,
            project: project.as_deref(),
            title: None,
            token,
            primary: a.primary,
            by: &who.agent,
        };
        store::save(app, tx, cfg, &new, a.replace)?;
        Ok(name)
    })?;
    saved(app, cfg, who, "routine_add", &name);
    super::row_of(app, cfg, &name)
}

/// Follow-ups of every saved routine.
fn saved(app: &SharedApp, cfg: &BlockCfg, who: &Caller, action: &str, name: &str) {
    let address = routines::address(&cfg.name, name);
    crate::core::notices::clear(app, &routines::rejected_key(&address));
    audit::record(app, audit::Entry::by(who, &cfg.name, action).target(address));
    routines::changed(app);
}

// ---- Names ----

/// The stored name of this trigger, else a new one made from project and title.
fn free_name(
    c: &Connection,
    cfg: &BlockCfg,
    entries: &[Entry],
    id: &str,
    project: Option<&str>,
    title: Option<&str>,
) -> Result<String> {
    if let Some(same) = entries.iter().find(|e| e.is_stored() && e.routine_id.as_deref() == Some(id)) {
        return Ok(same.name.clone());
    }
    let open = store::pending(c, Some(&cfg.name))?;
    let taken = |name: &str| entries.iter().any(|e| e.name == name) || open.iter().any(|r| r.name == name);
    let short = |text: &str, max: usize| text.chars().take(max).collect::<String>().trim_end_matches('-').to_string();
    let stem = project.map_or_else(|| AGENT.to_string(), |p| format!("{AGENT}-{p}"));
    let slug = short(&util::slugify(title.unwrap_or_default()), 20);
    let long = if slug.is_empty() { stem.clone() } else { format!("{stem}-{slug}") };
    let numbered = (2..=99).map(|n| format!("{}-{n}", short(&long, MAX_NAME - 3)));
    [short(&stem, MAX_NAME), short(&long, MAX_NAME)]
        .into_iter()
        .chain(numbered)
        .find(|name| !taken(name))
        .ok_or_else(|| Error::conflict("Every name for this routine is taken. Pass a name."))
}

// ---- routine_register ----

#[derive(Deserialize)]
pub(super) struct RegisterArgs {
    fire_url: String,
    claude_project: String,
    project: Option<String>,
    project_name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    create_new: bool,
    name: Option<String>,
    primary: Option<bool>,
}

enum Place {
    Existing(String),
    New(String, NewProject),
    /// Reason and candidates.
    Unclear(&'static str, Vec<Value>),
}

pub(super) fn register(app: &SharedApp, cfg: &BlockCfg, who: &Caller, a: RegisterArgs) -> Result<Value> {
    if !who.owner && who.agent != AGENT {
        return Err(Error::forbidden("Only the owner and claude may register a Claude routine."));
    }
    let id = trigger_id(&a.fire_url).ok_or_else(no_trigger)?;
    let title = line(&a.claude_project, MAX_TITLE);
    if title.is_empty() {
        return Err(Error::invalid("claude_project must be the title of the Claude Project."));
    }
    let given = check_name(a.name.as_deref())?;
    let base = app.cfg.public_url();
    let base = base.ok_or_else(|| Error::invalid("Set public_url before you register a routine."))?;
    let (project, new_project) = match place(app, who, &a, &title)? {
        Place::Existing(slug) => (slug, None),
        Place::New(slug, details) => (slug, Some(details)),
        Place::Unclear(reason, candidates) => {
            let project = a.project.as_deref();
            return Ok(with_prompt(json!({"pending": false, "reason": reason, "candidates": candidates}), project));
        }
    };
    let entries = store::entries(app, cfg)?;
    check_free(cfg, &entries, &id, given.as_deref())?;
    let now = util::now();
    let mut reg = Registration {
        id: hex::encode(util::random_bytes::<16>()),
        block: cfg.name.clone(),
        name: String::new(),
        routine_id: id,
        project: Some(project),
        new_project,
        title: Some(title),
        primary: a.primary,
        replaces: None,
        requested_by: who.agent.clone(),
        created_at: now,
        expires_at: now + LINK_LIFE,
    };
    let (code, superseded) = app.store.tx(|tx| open(tx, cfg, who, &entries, given, &mut reg))?;
    audit::record(
        app,
        audit::Entry {
            title: reg.title.clone().unwrap_or_default(),
            ..audit::Entry::by(who, &cfg.name, "routine_register")
        }
        .target(routines::address(&cfg.name, &reg.name))
        .outcome("pending", ""),
    );
    routines::changed(app);
    Ok(answer(&reg, &entries, &format!("{base}/routines/claim/{code}"), superseded))
}

fn answer(reg: &Registration, entries: &[Entry], link: &str, superseded: Vec<String>) -> Value {
    let first = !entries.iter().any(|e| e.agent == AGENT && e.project == reg.project);
    let mut out = json!({
        "pending": true, "link": link, "expires_in_s": LINK_LIFE as u64, "name": reg.name,
        "routine_id": reg.routine_id, "project": reg.project, "creates_project": reg.new_project.is_some(),
        "claude_project": reg.title, "primary": reg.primary.unwrap_or(first),
    });
    if !superseded.is_empty() {
        out["superseded"] = superseded.into();
    }
    out["next"] =
        "Give the link to the owner. They sign in, paste the token of the routine's API trigger and save it. \
                   Never ask for the token here. Then call routine_list to see the routine."
            .into();
    with_prompt(out, reg.project.as_deref())
}

fn with_prompt(mut out: Value, project: Option<&str>) -> Value {
    out["routine_prompt"] = guide::routine_prompt(AGENT, project).into();
    out["rule"] = guide::ROUTINE_RULE.into();
    out
}

/// Refuses what would touch a routine of the config or take the name of another one.
fn check_free(cfg: &BlockCfg, entries: &[Entry], id: &str, name: Option<&str>) -> Result<()> {
    let fixed =
        entries.iter().find(|e| !e.is_stored() && (e.routine_id.as_deref() == Some(id) || Some(&*e.name) == name));
    if let Some(e) = fixed {
        return Err(Error::conflict(format!(
            "Routine {} is set in the config of {}. Its token comes from there, not from a link.",
            e.name, cfg.name
        )));
    }
    match entries.iter().find(|e| Some(&*e.name) == name && e.routine_id.as_deref() != Some(id)) {
        Some(e) => Err(Error::conflict(format!("Another routine is already called {}. Choose another name.", e.name))),
        None => Ok(()),
    }
}

/// Stores the registration under a free name. Returns the code of its link and the names of those it replaces.
fn open(
    c: &Connection,
    cfg: &BlockCfg,
    who: &Caller,
    entries: &[Entry],
    given: Option<String>,
    reg: &mut Registration,
) -> Result<(String, Vec<String>)> {
    let title = |r: &Registration| r.title.as_deref().map(plain);
    let mut superseded = vec![];
    for old in store::pending(c, Some(&cfg.name))? {
        let same = old.project == reg.project && title(&old) == title(reg);
        if same && (who.owner || old.requested_by == who.agent) {
            store::close(c, &old.id)?;
            superseded.push(old.name);
        }
    }
    let waiting = store::pending(c, None)?;
    if waiting.iter().filter(|r| r.requested_by == who.agent).count() >= MAX_OPEN {
        return Err(Error::rate_limited("Ten registrations wait for the owner already. Finish those first."));
    }
    reg.name = match given {
        Some(name) if waiting.iter().any(|r| r.block == cfg.name && r.name == name) => {
            return Err(Error::conflict(format!(
                "A registration that waits for the owner already uses the name {name}."
            )));
        }
        Some(name) => name,
        None => free_name(c, cfg, entries, &reg.routine_id, reg.project.as_deref(), reg.title.as_deref())?,
    };
    Ok((store::open(c, reg)?, superseded))
}

// ---- Choosing the project ----

fn place(app: &SharedApp, who: &Caller, a: &RegisterArgs, title: &str) -> Result<Place> {
    let waiting: Vec<Registration> = app.store.with(|c| store::pending(c, None))?;
    let waiting: Vec<_> = waiting.into_iter().filter(|r| who.owner || r.requested_by == who.agent).collect();
    let project_name = a.project_name.as_deref().map(|n| line(n, MAX_TITLE)).filter(|n| !n.is_empty());
    let given = a.project.as_deref().map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty());
    let Some(slug) = given.map(|p| p.strip_prefix("project:").map(str::to_string).unwrap_or(p)) else {
        let all = known(app, who)?;
        let linked: Vec<_> =
            all.iter().filter(|p| p["links"][LINK_KEY].as_str().is_some_and(|t| plain(t) == plain(title))).collect();
        if let [only] = linked[..] {
            return Ok(Place::Existing(only["slug"].as_str().unwrap_or_default().into()));
        }
        let asked: Vec<&str> = [Some(title), project_name.as_deref()].into_iter().flatten().collect();
        let reason = "It is not clear which project this Claude Project belongs to.";
        return Ok(Place::Unclear(reason, candidates(&all, &waiting, &asked)));
    };
    let out_of_scope = || Error::forbidden(format!("Your key does not cover project '{slug}'."));
    if let Some(project) = projects::get(app, &slug)? {
        if !projects::visible(app, who, &slug)? || !who.in_scope(Some(&slug)) {
            return Err(out_of_scope());
        }
        if project["archived"] == true {
            return Err(Error::conflict(format!("Project '{slug}' is archived.")));
        }
        return Ok(Place::Existing(slug));
    }
    if !projects::valid_slug(&slug) {
        return Err(Error::invalid(
            "project must be a slug of at most 48 lowercase letters, digits and dashes, and not 'general'.",
        ));
    }
    if !who.in_scope(Some(&slug)) {
        return Err(out_of_scope());
    }
    if let Some(details) =
        waiting.iter().find(|r| r.project.as_ref() == Some(&slug)).and_then(|r| r.new_project.clone())
    {
        return Ok(Place::New(slug, details));
    }
    if !a.create_new {
        let asked: Vec<&str> =
            [Some(slug.as_str()), project_name.as_deref(), Some(title)].into_iter().flatten().collect();
        let similar = candidates(&known(app, who)?, &waiting, &asked);
        if !similar.is_empty() {
            return Ok(Place::Unclear("There is no such project yet, but similar ones exist.", similar));
        }
    }
    let description = a.description.as_deref().map(|d| d.trim().chars().take(MAX_DESCRIPTION).collect());
    Ok(Place::New(slug, NewProject { name: project_name, description }))
}

/// Active projects the caller may use.
fn known(app: &SharedApp, who: &Caller) -> Result<Vec<Value>> {
    let mut out = vec![];
    for project in projects::all(app, false)? {
        let slug = project["slug"].as_str().unwrap_or_default();
        if who.in_scope(Some(slug)) && projects::visible(app, who, slug)? {
            out.push(project);
        }
    }
    Ok(out)
}

/// Projects that look like one of the `asked` names, best first.
fn candidates(known: &[Value], waiting: &[Registration], asked: &[&str]) -> Vec<Value> {
    let score = |names: &[&str]| {
        let pairs = names.iter().flat_map(|n| asked.iter().map(|a| similarity(a, n)));
        (pairs.fold(0.0, f64::max) * 100.0).round() / 100.0
    };
    let mut out: Vec<(f64, Value)> = vec![];
    for p in known {
        let titles = p["links"].as_object().into_iter().flatten().filter(|(k, _)| k.ends_with("_project"));
        let names: Vec<&str> =
            [&p["slug"], &p["name"]].into_iter().chain(titles.map(|(_, v)| v)).filter_map(Value::as_str).collect();
        let score = score(&names);
        out.push((score, json!({"slug": p["slug"], "name": p["name"], "links": p["links"], "score": score})));
    }
    for r in waiting {
        let (Some(slug), Some(new)) = (&r.project, &r.new_project) else { continue };
        if out.iter().any(|(_, c)| c["slug"] == slug.as_str()) {
            continue;
        }
        let name = new.name.as_deref().unwrap_or(slug);
        let score =
            score(&[Some(slug.as_str()), Some(name), r.title.as_deref()].into_iter().flatten().collect::<Vec<_>>());
        let links = json!({LINK_KEY: r.title});
        out.push((score, json!({"slug": slug, "name": name, "links": links, "score": score, "pending": true})));
    }
    out.retain(|(score, _)| *score >= MIN_SCORE);
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out.into_iter().map(|(_, c)| c).collect()
}

/// Lowercase letters and digits only.
fn plain(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (plain(a).chars().collect(), plain(b).chars().collect());
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    if a == b {
        1.0
    } else if short.len() >= 3 && long.windows(short.len()).any(|w| w == &short[..]) {
        0.9
    } else {
        2.0 * common(&a, &b) as f64 / (a.len() + b.len()) as f64
    }
}

/// Characters in common: the longest run both have, then the same to its left and right.
fn common(a: &[char], b: &[char]) -> usize {
    let (mut best, mut at) = (0, (0, 0));
    let mut before = vec![0; b.len() + 1];
    for (i, x) in a.iter().enumerate() {
        let mut row = vec![0; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            if x == y {
                row[j + 1] = before[j] + 1;
                if row[j + 1] > best {
                    best = row[j + 1];
                    at = (i + 1 - best, j + 1 - best);
                }
            }
        }
        before = row;
    }
    if best == 0 {
        return 0;
    }
    best + common(&a[..at.0], &b[..at.1]) + common(&a[at.0 + best..], &b[at.1 + best..])
}

// ---- Finishing ----

pub(super) fn gone() -> Error {
    Error::new(410, "claim_unavailable", "This link is unknown, used, replaced or expired. Ask for a new one.")
}

/// Completes a registration with the token the owner entered. Nothing is saved unless the link is still usable.
pub(super) fn finish(app: &SharedApp, cfg: &BlockCfg, who: &Caller, reg: &Registration, token: &str) -> Result<()> {
    create_project(app, who, reg)?;
    app.store.tx(|tx| {
        let still = store::usable(app, tx, &store::Key::Id(reg.id.clone()))?.is_some();
        if !still || !store::close(tx, &reg.id)? {
            return Err(gone());
        }
        if reg.replaces.is_some() {
            return store::replace_token(app, tx, &cfg.name, &reg.name, token);
        }
        let new = Added {
            name: &reg.name,
            routine_id: &reg.routine_id,
            project: reg.project.as_deref(),
            title: reg.title.as_deref(),
            token,
            primary: reg.primary,
            by: &reg.requested_by,
        };
        store::save(app, tx, cfg, &new, false)
    })?;
    if let (Some(project), Some(title), None) = (&reg.project, &reg.title, &reg.replaces) {
        link_project(app, who, project, title);
    }
    routines::forget_status(app, &routines::address(&cfg.name, &reg.name))?;
    saved(app, cfg, who, "routine_claim", &reg.name);
    Ok(())
}

/// Two registrations can wait for one new project; the first to finish creates it.
fn create_project(app: &SharedApp, who: &Caller, reg: &Registration) -> Result<()> {
    let (Some(slug), Some(new)) = (&reg.project, &reg.new_project) else { return Ok(()) };
    if projects::get(app, slug)?.is_some() {
        return Ok(());
    }
    let name = new.name.as_deref().or(reg.title.as_deref()).unwrap_or(slug);
    let description = new.description.as_deref().unwrap_or_default();
    match projects::create(app, who, slug, name, description, json!({LINK_KEY: reg.title}), false) {
        Err(_) if projects::get(app, slug)?.is_some() => Ok(()),
        done => done.map(drop),
    }
}

/// Notes the title on the project, unless it is linked to another Claude Project already.
fn link_project(app: &SharedApp, who: &Caller, project: &str, title: &str) {
    let linked = projects::get(app, project).map(|p| p.is_none_or(|p| p["links"][LINK_KEY].is_string()));
    let done = linked.and_then(|linked| match linked {
        true => Ok(()),
        false => projects::set_link(app, who, project, LINK_KEY, title.into()),
    });
    if let Err(e) = done {
        tracing::warn!(project, "Claude Project not linked: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similar_names() {
        assert_eq!(similarity("My App!", "my-app"), 1.0);
        assert_eq!(similarity("app", "webapp"), 0.9);
        assert_eq!(similarity("ap", "app"), 0.8);
        // "website" and "wobsite" share "w" and "bsite".
        assert!((similarity("website", "wobsite") - 12.0 / 14.0).abs() < 1e-9);
        assert_eq!(similarity("", "x"), 0.0);
        assert!(similarity("alpha", "billing") < MIN_SCORE);
    }

    #[test]
    fn titles_become_one_line() {
        assert_eq!(line(" a\n b\u{7} ", 120), "a b");
        assert_eq!(line(&"x".repeat(200), 120).len(), 120);
    }
}
