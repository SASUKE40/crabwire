//! Claude Code auto-memory files (section 10.5).

use super::event::claude_config;
use crate::{
    companion::{
        client::printable,
        state::{self, expand_home},
    },
    util,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};

const MAX_CHARS: usize = 20_000;
const MAX_SETTINGS: u64 = 64 * 1024;
const MAX_KEY: usize = 512;

/// One memory file as the hook process sends it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    /// `<project>/<file>.md`; never an absolute path.
    pub path: String,
    pub content: String,
    pub kind: String,
}

impl Memory {
    /// The file a `PostToolUse` event of Claude Code just wrote, if it is an auto-memory file.
    pub fn from_input(input: &Value, env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let tool = input["tool_name"].as_str()?;
        if input["hook_event_name"] != "PostToolUse" || !["Write", "Edit", "MultiEdit"].contains(&tool) {
            return None;
        }
        let file = Path::new(input["tool_input"]["file_path"].as_str()?);
        if !file.is_absolute() || !valid_name(file) {
            return None;
        }
        let file = file.canonicalize().ok().filter(|f| valid_name(f))?;
        let config = claude_config(env).canonicalize().ok()?;
        let folder = file.parent()?;
        let (base, project) = match project_of(&config, folder) {
            Some(project) => (config, project),
            None => {
                let custom = custom_dir(&config)?.canonicalize().ok().filter(|dir| dir == folder)?;
                let name = custom.file_name()?.to_str()?.to_string();
                (custom, name)
            }
        };
        let memory = Self {
            path: format!("{project}/{}", file.file_name()?.to_str()?),
            content: read_text(&base, &file)?,
            kind: "auto-memory".into(),
        };
        memory.valid().then_some(memory)
    }

    pub fn valid(&self) -> bool {
        let Some((project, file)) = self.path.split_once('/') else { return false };
        self.kind == "auto-memory"
            && !project.is_empty()
            && ![".", ".."].contains(&project)
            && !file.contains('/')
            && !self.path.contains('\\')
            && printable(&self.path)
            && self.path.chars().count() <= MAX_KEY
            && valid_name(Path::new(file))
            && self.content.chars().count() <= MAX_CHARS
    }

    /// Payload of the `memory.sync` event.
    pub fn payload(&self, dir: &str) -> Value {
        let (fields, body) = split_front_matter(&self.content);
        let field = |name: &str| fields.iter().find(|(key, _)| *key == name).map(|(_, value)| one_line(value));
        let heading = || {
            let mut lines = body.lines().filter_map(|line| {
                let text = line.trim_start_matches('#');
                let level = line.len() - text.len();
                ((1..=6).contains(&level) && text.starts_with(' ')).then(|| one_line(text))
            });
            lines.find(|t| !t.is_empty())
        };
        let filled = |text: &String| !text.is_empty();
        let stem = || Path::new(&self.path).file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let title = field("name").filter(filled).or_else(|| field("description").filter(filled)).or_else(heading);
        let title = util::clip(&title.unwrap_or_else(stem), 200);
        let tags: Vec<String> = field("type").filter(filled).into_iter().collect();
        json!({
            "source": "claude-code-auto-memory",
            "dir": dir,
            "items": [{"source_key": self.path, "title": title, "body": body, "tags": tags}],
        })
    }
}

fn valid_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let lower = name.to_lowercase();
    printable(name)
        && name.ends_with(".md")
        && name.len() > 3
        && !name.starts_with('.')
        && !["memory.md", "claude.md", "claude.local.md", "agents.md"].contains(&lower.as_str())
}

/// `<config>/projects/<project>/memory` gives the project.
fn project_of(config: &Path, folder: &Path) -> Option<String> {
    let parts: Vec<&str> = folder.strip_prefix(config).ok()?.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    match parts[..] {
        ["projects", project, "memory"] => Some(project.to_string()),
        _ => None,
    }
}

/// The folder the user chose in Claude Code's own settings.
fn custom_dir(config: &Path) -> Option<PathBuf> {
    let mut bytes = vec![];
    let file = fs::File::open(config.join("settings.json")).ok().filter(|f| f.metadata().is_ok_and(|m| m.is_file()))?;
    file.take(MAX_SETTINGS + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_SETTINGS {
        return None;
    }
    let settings: Value = serde_json::from_slice(&bytes).ok()?;
    Some(expand_home(settings["autoMemoryDirectory"].as_str()?)).filter(|dir| dir.is_absolute())
}

/// Reads a regular file of the current user below `base` without passing through a link.
fn read_text(base: &Path, file: &Path) -> Option<String> {
    let below = file.parent()?.ancestors().take_while(|dir| *dir != base);
    for dir in below {
        fs::symlink_metadata(dir).ok().filter(|m| m.is_dir())?;
    }
    let opened = state::no_follow(OpenOptions::new().read(true)).open(file).ok()?;
    let meta = opened.metadata().ok()?;
    if !meta.is_file() || !state::owned(&meta) {
        return None;
    }
    let mut text = String::new();
    opened.take(4 * MAX_CHARS as u64 + 1).read_to_string(&mut text).ok()?;
    (text.chars().count() <= MAX_CHARS).then_some(text)
}

/// Leading `key: value` lines between two `---` lines, and the text after them.
fn split_front_matter(text: &str) -> (Vec<(&str, &str)>, &str) {
    let plain = (vec![], text);
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else { return plain };
    let mut fields = vec![];
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        at += line.len();
        if line.trim_end() == "---" {
            return (fields, rest[at..].trim_start_matches(['\r', '\n']));
        }
        if let Some((key, value)) = line.split_once(':') {
            fields.push((key.trim(), unquote(value.trim())));
        }
    }
    plain
}

fn unquote(value: &str) -> &str {
    let inner = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q));
    inner.unwrap_or(value)
}

fn one_line(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    words.chars().filter(|c| printable(c.encode_utf8(&mut [0; 4]))).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            fs::create_dir_all(home.0.path().join("projects/-work-app/memory")).unwrap();
            home
        }
        fn write(&self, path: &str, text: &str) -> PathBuf {
            let file = self.0.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, text).unwrap();
            file
        }
        fn read(&self, file: &Path) -> Option<Memory> {
            let config = self.0.path().to_string_lossy().into_owned();
            let env = |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| config.clone());
            let input =
                json!({"hook_event_name": "PostToolUse", "tool_name": "Write", "tool_input": {"file_path": file}});
            Memory::from_input(&input, &env)
        }
    }

    #[test]
    fn finds_project_memory_files() {
        let home = Home::new();
        let file = home.write("projects/-work-app/memory/style.md", "text");
        assert_eq!(
            home.read(&file).unwrap(),
            Memory { path: "-work-app/style.md".into(), content: "text".into(), kind: "auto-memory".into() }
        );
        for other in ["MEMORY.md", "Claude.md", ".hidden.md", "notes.txt", "deep/style.md"] {
            assert!(home.read(&home.write(&format!("projects/-work-app/memory/{other}"), "x")).is_none(), "{other}");
        }
        assert!(home.read(&home.write("projects/-work-app/style.md", "x")).is_none());
        assert!(home.read(&home.write("projects/-work-app/memory/long.md", &"\u{e9}".repeat(MAX_CHARS))).is_some());
        assert!(home.read(&home.write("projects/-work-app/memory/long.md", &"\u{e9}".repeat(MAX_CHARS + 1))).is_none());
    }

    #[test]
    fn links_cannot_leave_the_folder() {
        let home = Home::new();
        let memory = home.0.path().join("projects/-work-app/memory");
        let outside = home.write("private/secret.md", "secret");
        symlink(&outside, memory.join("a.md")).unwrap();
        assert!(home.read(&memory.join("a.md")).is_none());
        home.write("projects/-work-app/memory/MEMORY.md", "index");
        symlink(memory.join("MEMORY.md"), memory.join("b.md")).unwrap();
        assert!(home.read(&memory.join("b.md")).is_none());
        fs::create_dir_all(home.0.path().join("projects/other")).unwrap();
        symlink(home.0.path().join("private"), home.0.path().join("projects/other/memory")).unwrap();
        assert!(home.read(&home.0.path().join("projects/other/memory/secret.md")).is_none());
    }

    #[test]
    fn a_custom_directory_counts_directly() {
        let home = Home::new();
        let file = home.write("notes/style.md", "x");
        assert!(home.read(&file).is_none());
        let settings = json!({"autoMemoryDirectory": home.0.path().join("notes")});
        home.write("settings.json", &settings.to_string());
        assert_eq!(home.read(&file).unwrap().path, "notes/style.md");
        assert!(home.read(&home.write("notes/sub/style.md", "x")).is_none());
        home.write("settings.json", &format!("{settings}{}", " ".repeat(MAX_SETTINGS as usize)));
        assert!(home.read(&file).is_none());
    }

    #[test]
    fn titles_and_tags() {
        let item = |content: &str| {
            let memory = Memory { path: "p/file-name.md".into(), content: content.into(), kind: "auto-memory".into() };
            let payload = memory.payload("app");
            assert_eq!((&payload["source"], &payload["dir"]), (&json!("claude-code-auto-memory"), &json!("app")));
            let item = &payload["items"][0];
            assert_eq!(item["source_key"], "p/file-name.md");
            (
                item["title"].as_str().unwrap().to_string(),
                item["body"].as_str().unwrap().to_string(),
                item["tags"].clone(),
            )
        };
        assert_eq!(
            item("---\nname: \"Code style\"\ndescription: d\ntype: feedback\n---\n\nUse tabs."),
            ("Code style".into(), "Use tabs.".into(), json!(["feedback"]))
        );
        assert_eq!(item("---\ndescription: 'How'\n---\nx").0, "How");
        assert_eq!(item("intro\n## The heading\nx").0, "The heading");
        assert_eq!(item("#hash only"), ("file-name".into(), "#hash only".into(), json!([])));
        assert_eq!(item("---\nname: x\nno end").1, "---\nname: x\nno end");
        assert_eq!(item(&format!("# {}", "a".repeat(300))).0.chars().count(), 200);
    }
}
