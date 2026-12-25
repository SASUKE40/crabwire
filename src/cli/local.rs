//! Commands that work on the instance directory (docs/spec/22-config-cli.md section 9.6).

use super::{BlocksCommand, Command, ConfigCommand, Dir, RoutineCommand, client::stuck_line};
use crate::{
    Error, Result,
    app::{App, SharedApp},
    config::{self, Config},
    core::{audit, memory, messaging, status, targets, wakes},
};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub async fn run(cmd: Command) -> Result<i32> {
    match cmd {
        Command::Config { command: ConfigCommand::Migrate { file, dir } } => print!("{}", migrate(file, &dir)?),
        Command::Blocks { command: BlocksCommand::List(dir) } => print!("{}", block_list(&open(&dir)?)),
        Command::Blocks { command: BlocksCommand::Show { name, dir } } => {
            println!("{}", serde_json::to_string_pretty(&open(&dir)?.block(&name)?.manifest())?);
        }
        Command::Blocks { command: BlocksCommand::Check { name, dir } } => {
            print!("{}", check(&open(&dir)?, name.as_deref())?);
        }
        Command::Targets(dir) => {
            let (text, errors) = target_list(&open(&dir)?).await?;
            print!("{text}");
            errors.iter().for_each(|e| eprintln!("crabwire: {e}"));
        }
        Command::Export { to, dir } => {
            let count = export(&open(&dir)?, &to)?;
            println!("exported {count} memories to {}", to.display());
        }
        Command::Log { limit, dir } => log(&open(&dir)?, limit)?.iter().for_each(|row| println!("{row}")),
        Command::Routine { command: RoutineCommand::Stuck(dir) } => {
            let stuck = messaging::stuck_handles(&existing(&dir)?)?;
            println!("Stuck handles: {}", stuck.len());
            stuck.iter().for_each(|s| println!("{}", stuck_line(s)));
        }
        Command::Routine { command: RoutineCommand::Wake { handle, dir, .. } } => {
            return wake(&existing(&dir)?, handle).await;
        }
        _ => return Err(Error::internal("this is not a local command")),
    }
    Ok(0)
}

/// The instance without its background work. One that never ran is looked at in memory, so that nothing is created: a
/// database would make the first `up` think that it has run before.
fn open(dir: &Dir) -> Result<SharedApp> {
    let cfg = Config::load(dir.dir.as_deref())?;
    if has_database(&cfg) { App::new(cfg) } else { App::in_memory(cfg) }
}

/// As [`open`], for commands that make no sense without a database.
fn existing(dir: &Dir) -> Result<SharedApp> {
    let cfg = Config::load(dir.dir.as_deref())?;
    if has_database(&cfg) {
        return App::new(cfg);
    }
    let place = cfg.data_dir();
    Err(config::error(format!("There is no database in {}. Name the instance with --dir.", place.display())))
}

fn has_database(cfg: &Config) -> bool {
    cfg.data_dir().join(config::DATABASE).is_file()
}

fn migrate(file: Option<PathBuf>, dir: &Dir) -> Result<String> {
    let file = match file {
        Some(file) => file,
        None => Config::load(dir.dir.as_deref())?
            .file
            .ok_or_else(|| config::error("This instance has no configuration file. Name one."))?,
    };
    let text = std::fs::read_to_string(&file)
        .map_err(|e| config::error(format!("Cannot read {}: {}.", file.display(), e.kind())))?;
    config::migrate(&text)
}

/// Columns padded to the same width, two spaces apart.
fn columns(rows: &[Vec<String>]) -> String {
    let width = |i: usize| rows.iter().filter_map(|r| r.get(i)).map(|c| c.chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..rows.iter().map(Vec::len).max().unwrap_or(0)).map(width).collect();
    let line = |row: &Vec<String>| {
        let cells: Vec<String> = row.iter().zip(&widths).map(|(cell, w)| format!("{cell:w$}")).collect();
        format!("{}\n", cells.join("  ").trim_end())
    };
    rows.iter().map(line).collect()
}

/// Names of the configured blocks in their order, then of the others that are in use.
fn block_names(app: &SharedApp) -> Vec<String> {
    let mut names: Vec<String> = app.cfg.blocks().into_iter().map(|b| b.name).collect();
    for (name, block) in app.blocks() {
        let health = block.health(app, true);
        if !names.contains(name) && health["configured"] == true && health["online"] == true {
            names.push(name.clone());
        }
    }
    names
}

fn block_list(app: &SharedApp) -> String {
    let rows = block_names(app).into_iter().filter_map(|name| {
        let block = app.blocks().get(&name)?;
        let manifest = block.manifest();
        let level = |l: Option<&str>| l.unwrap_or("-").to_string();
        let online = if block.health(app, true)["online"] == false { "offline" } else { "online" };
        Some(vec![
            name,
            block.cfg().kind.clone(),
            manifest.kind.into(),
            level(manifest.level.out),
            level(manifest.level.in_),
            online.into(),
        ])
    });
    columns(&rows.collect::<Vec<_>>())
}

/// One line per block. Without a name: every configured block, and those that the environment sets up in part.
fn check(app: &SharedApp, name: Option<&str>) -> Result<String> {
    let setup = &status::full(app, true)?["block_setup"];
    let names = match name {
        Some(name) => vec![name.to_string()],
        None => {
            let mut names = block_names(app);
            names.extend(app.cfg.missing_env.keys().filter(|k| !names.contains(k)).cloned().collect::<Vec<_>>());
            names
        }
    };
    let mut out = String::new();
    for name in names {
        let block = app.blocks().get(&name);
        let row = &setup[block.map_or(name.as_str(), |b| b.cfg().kind.as_str())];
        let row = if row.is_null() { &setup[&name] } else { row };
        if block.is_none() && row.is_null() {
            app.block(&name)?;
        }
        let mut needs: Vec<String> =
            row["missing_env"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        if !needs.is_empty() {
            needs = vec![format!("set {}", needs.join(", "))];
        }
        if let Some(block) = block {
            let health = block.health(app, true);
            needs.extend(health["next_step"].as_str().map(str::to_string));
            needs.extend(health["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).map(Into::into));
        } else if needs.is_empty() {
            needs.push("add it to the configuration".into());
        }
        out += &match needs.as_slice() {
            [] => format!("{name}: ready\n"),
            needs => format!("{name}: {}\n", needs.join("; ")),
        };
    }
    Ok(out)
}

async fn target_list(app: &SharedApp) -> Result<(String, Vec<String>)> {
    let (rows, errors) = targets::all(app, false).await?;
    let row = |t: crate::types::Target| vec![t.address, t.level.unwrap_or_else(|| "-".into()), t.slugs.join(", ")];
    let errors = errors.into_iter().map(|(block, e)| format!("{block}: {e}")).collect();
    Ok((columns(&rows.into_iter().map(row).collect::<Vec<_>>()), errors))
}

/// The writer removes files of deleted memories from its folders, so it only gets a directory that is its own.
fn export(app: &SharedApp, to: &Path) -> Result<usize> {
    let own = std::fs::read_to_string(to.join("INDEX.md")).is_ok_and(|text| text.starts_with("# Memory index"));
    let used = std::fs::read_dir(to).is_ok_and(|mut entries| entries.next().is_some());
    if used && !own {
        return Err(Error::conflict(format!("{} holds other files. Choose an empty directory.", to.display())));
    }
    memory::export_files(app, to)
}

/// The latest rows, oldest first.
fn log(app: &SharedApp, limit: i64) -> Result<Vec<Value>> {
    let limit = u32::try_from(limit).unwrap_or(u32::MAX);
    let mut rows = audit::list(app, &audit::Filter { limit, ..Default::default() })?;
    rows.reverse();
    Ok(rows)
}

/// Wakes for one conversation, or for all whose wake failed. Exit code 1 when one of them does not start.
async fn wake(app: &SharedApp, handle: Option<String>) -> Result<i32> {
    let handles = match handle {
        Some(handle) => vec![handle],
        None => failed(app)?,
    };
    if handles.is_empty() {
        println!("No wake has failed.");
    }
    let mut code = 0;
    for handle in handles {
        let done = wakes::retry(app, &handle).await?;
        let text = |key: &str| done[key].as_str().unwrap_or_default();
        let routine = text("routine");
        let reason = if text("reason").is_empty() { text("note") } else { text("reason") };
        match text("outcome") {
            "fired" if done["already_fired"] == true => println!("{routine} was already woken for {handle}."),
            "fired" => println!("Woke {routine} for {handle}."),
            "queued" | "superseded" => println!("The wake of {routine} for {handle} waits: {reason}"),
            _ => {
                eprintln!("crabwire: {routine} was not woken for {handle}: {reason}");
                code = 1;
            }
        }
    }
    Ok(code)
}

/// An uncertain wake is left out: it may have started the routine, so only its own handle repeats it.
fn failed(app: &SharedApp) -> Result<Vec<String>> {
    let mut handles = wakes::failed_handles(app)?;
    for stuck in messaging::stuck_handles(app)? {
        let handle = stuck["handle"].as_str().filter(|_| stuck["reason"] == "wake_out_of_scope");
        if let Some(handle) = handle.filter(|h| !handles.iter().any(|x| x == h)) {
            handles.push(handle.into());
        }
    }
    Ok(handles)
}

#[cfg(test)]
mod tests;
