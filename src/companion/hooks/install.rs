//! `crabwire hook NAME --install-plugin` (section 10.6).

use crate::{
    Error, Result,
    companion::state::{self, xdg_config},
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const AMP: &str = include_str!("plugins/amp.ts");
const ANTIGRAVITY: [(&str, &str); 2] = [
    ("plugin.json", include_str!("plugins/antigravity/plugin.json")),
    ("hooks.json", include_str!("plugins/antigravity/hooks.json")),
];

pub async fn plugin(name: &str) -> Result<i32> {
    match name {
        "amp" => println!("{}", install_amp(&xdg_config())?.display()),
        "antigravity" => {
            let dir = copy_plugin(&xdg_config(), name, &ANTIGRAVITY)?;
            finish(Command::new("agy").args(["plugin", "install"]).arg(&dir), name)?;
            println!("The Antigravity plugin is installed.");
        }
        _ => {
            return Err(Error::not_found(
                "this version of crabwire does not include the OpenClaw plugin; connect OpenClaw to the server's MCP URL instead",
            ));
        }
    }
    Ok(0)
}

fn install_amp(config: &Path) -> Result<PathBuf> {
    let dir = config.join("amp/plugins");
    fs::create_dir_all(&dir)?;
    state::write_atomic(&dir, "crabwire.ts", AMP.as_bytes())?;
    Ok(dir.join("crabwire.ts"))
}

/// Replaces `<config>/crabwire/plugins/<name>`.
fn copy_plugin(config: &Path, name: &str, files: &[(&str, &str)]) -> Result<PathBuf> {
    let dir = config.join("crabwire/plugins").join(name);
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    for (file, text) in files {
        state::write_atomic(&dir, file, text.as_bytes())?;
    }
    Ok(dir)
}

/// The tool's own installer talks to the user directly.
fn finish(command: &mut Command, name: &str) -> Result<()> {
    if command.status().is_ok_and(|status| status.success()) {
        return Ok(());
    }
    let program = command.get_program().to_string_lossy();
    Err(Error::upstream(format!(
        "`{program}` did not install the plugin. Check that it is on your PATH, then run `crabwire hook {name} --install-plugin` again"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn amp_replaces_the_old_file_and_leaves_nothing_else() {
        let config = tempfile::tempdir().unwrap();
        let file = install_amp(config.path()).unwrap();
        fs::write(&file, "old").unwrap();
        assert_eq!(install_amp(config.path()).unwrap(), config.path().join("amp/plugins/crabwire.ts"));
        assert_eq!(fs::read_to_string(&file).unwrap(), AMP);
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn copied_plugins_replace_the_old_copy() {
        let config = tempfile::tempdir().unwrap();
        let dir = copy_plugin(config.path(), "antigravity", &ANTIGRAVITY).unwrap();
        fs::write(dir.join("stale"), "x").unwrap();
        copy_plugin(config.path(), "antigravity", &ANTIGRAVITY).unwrap();
        assert!(!dir.join("stale").exists() && dir.join("hooks.json").exists());
        assert!(finish(&mut Command::new("/nonexistent/agy"), "antigravity").is_err());
    }

    #[test]
    fn shipped_hooks_only_name_events_the_companion_knows() {
        let read = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let claude = read(include_str!("../../../plugins/claude-code/hooks/hooks.json"));
        let codex = read(include_str!("../../../plugins/codex/hooks.json"));
        let antigravity = read(ANTIGRAVITY[1].1);
        for (name, events) in
            [("claude-code", &claude["hooks"]), ("codex", &codex["hooks"]), ("antigravity", &antigravity["crabwire"])]
        {
            for (event, groups) in events.as_object().unwrap() {
                let sample = super::super::event::Event {
                    harness: name.into(),
                    hook_event_name: event.clone(),
                    notification_type: "idle_prompt".into(),
                    ..Default::default()
                };
                assert!(sample.state().is_some() || event == "PostToolUse", "{name} {event}");
                assert!(groups.to_string().contains(&format!("crabwire hook {name}")));
            }
        }
    }
}
