//! Scopes, names and `/memories/...` paths.

use crate::{Error, Result};
use percent_encoding::percent_decode_str;
use regex::Regex;
use std::{fmt, sync::LazyLock};

pub const ROOT: &str = "/memories";

static NAMESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,39}(/[a-z0-9][a-z0-9_.-]{0,59}){0,2}$").unwrap());
static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,79}$").unwrap());
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^mem_[0-9]{13}[0-9a-f]{8}$").unwrap());
static SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,47}$").unwrap());
static AGENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,39}$").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    General,
    Project(String),
    Agent(String),
}

impl Scope {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim().to_lowercase();
        match text.split_once(':') {
            None if text == "general" => Ok(Self::General),
            Some(("project", slug)) => Self::project(slug),
            Some(("agent", name)) if AGENT.is_match(name) => Ok(Self::Agent(name.into())),
            _ => Err(Error::invalid("scope must be general, project:<slug> or agent:<name>")),
        }
    }

    /// From a `project` argument: `atlas` or `project:atlas`, any case.
    pub fn project(text: &str) -> Result<Self> {
        let slug = text.trim().to_lowercase();
        let slug = slug.strip_prefix("project:").unwrap_or(&slug);
        if slug == "general" || !SLUG.is_match(slug) {
            return Err(no_project(slug));
        }
        Ok(Self::Project(slug.into()))
    }

    /// Path of the scope below the root, which is also its folder in archives.
    pub fn folder(&self) -> String {
        match self {
            Self::General => "general".into(),
            Self::Project(slug) => format!("projects/{slug}"),
            Self::Agent(name) => format!("agents/{name}"),
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::General => f.write_str("general"),
            Self::Project(slug) => write!(f, "project:{slug}"),
            Self::Agent(name) => write!(f, "agent:{name}"),
        }
    }
}

/// The same text for a missing project and for a private one the caller has no grant for.
pub fn no_project(slug: &str) -> Error {
    Error::not_found(format!("no project '{slug}'; see project_list, or create it with project_create"))
}

pub fn is_id(text: &str) -> bool {
    ID.is_match(text)
}

pub fn check_namespace(text: &str) -> Result<()> {
    // A folder called `x.md` could not be told apart from a file.
    if NAMESPACE.is_match(text) && !text.split('/').any(|s| stem(s).is_some()) {
        return Ok(());
    }
    Err(Error::invalid(
        "namespace must be lowercase segments like 'profile', 'decisions' or 'notes/meetings' (max 3 levels)",
    ))
}

pub fn check_key(text: &str) -> Result<()> {
    if is_id(text) {
        return Err(Error::invalid("a key cannot have the form of a memory id; pass id to change that entry"));
    }
    if KEY.is_match(text) {
        return Ok(());
    }
    Err(Error::invalid(
        "key must be 1 to 80 lowercase letters, digits, '-', '_' or '.', starting with a letter or digit",
    ))
}

/// File name without its `.md` or `.txt` ending.
pub fn stem(name: &str) -> Option<&str> {
    name.strip_suffix(".md").or_else(|| name.strip_suffix(".txt")).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Root,
    Projects,
    Agents,
    Folder {
        scope: Scope,
        namespace: Option<String>,
    },
    /// `name` is a key, or the id of an entry without one.
    File {
        scope: Scope,
        namespace: String,
        name: String,
    },
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(ROOT)?;
        match self {
            Self::Root => Ok(()),
            Self::Projects => f.write_str("/projects"),
            Self::Agents => f.write_str("/agents"),
            Self::Folder { scope, namespace: None } => write!(f, "/{}", scope.folder()),
            Self::Folder { scope, namespace: Some(ns) } => write!(f, "/{}/{ns}", scope.folder()),
            Self::File { scope, namespace, name } => write!(f, "/{}/{namespace}/{name}.md", scope.folder()),
        }
    }
}

impl Place {
    pub fn parse(raw: &str) -> Result<Self> {
        let bad = || Error::invalid("Error: Use a valid path under /memories.");
        let path = percent_decode_str(raw).decode_utf8().map_err(|_| bad())?;
        let slashes = |s: &str| s.matches('/').count();
        if slashes(&path) != slashes(raw) || path.contains('\\') || path.chars().any(char::is_control) {
            return Err(bad());
        }
        let rest = path.strip_prefix(ROOT).ok_or_else(bad)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Ok(Self::Root);
        }
        let parts: Vec<&str> = rest.strip_prefix('/').ok_or_else(bad)?.split('/').collect();
        if parts.len() > 7 || parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
            return Err(bad());
        }
        match parts.as_slice() {
            ["projects"] => Ok(Self::Projects),
            ["agents"] => Ok(Self::Agents),
            ["general", rest @ ..] => Self::inside(Scope::General, rest),
            ["projects", slug, rest @ ..] if SLUG.is_match(slug) && *slug != "general" => {
                Self::inside(Scope::Project(slug.to_string()), rest)
            }
            ["agents", name, rest @ ..] if AGENT.is_match(name) => Self::inside(Scope::Agent(name.to_string()), rest),
            _ => Err(bad()),
        }
    }

    fn inside(scope: Scope, parts: &[&str]) -> Result<Self> {
        let named = |ok: bool| {
            ok.then_some(()).ok_or_else(|| {
                Error::invalid(
                    "Error: Use a valid path under /memories. It has 1 to 3 topic folders and names of lowercase \
                     letters, digits, '-', '_' and '.', for example /memories/general/notes/build.md",
                )
            })
        };
        let Some((last, folders)) = parts.split_last() else { return Ok(Self::Folder { scope, namespace: None }) };
        let Some(name) = stem(last) else {
            let namespace = parts.join("/");
            named(check_namespace(&namespace).is_ok())?;
            return Ok(Self::Folder { scope, namespace: Some(namespace) });
        };
        let namespace = folders.join("/");
        named(check_namespace(&namespace).is_ok() && KEY.is_match(name))?;
        Ok(Self::File { scope, namespace, name: name.into() })
    }

    pub fn missing(&self) -> Error {
        Error::not_found(format!("Error: The path {self} does not exist. Please provide a valid path."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip() {
        for path in [
            "/memories",
            "/memories/projects",
            "/memories/general/notes",
            "/memories/agents/codex",
            "/memories/projects/atlas/a/b/c/retry.md",
        ] {
            assert_eq!(Place::parse(path).unwrap().to_string(), path);
        }
        assert_eq!(Place::parse("/memories/general/notes/x.txt").unwrap().to_string(), "/memories/general/notes/x.md");
        assert_eq!(Place::parse("/memories/general/n%6ftes/").unwrap().to_string(), "/memories/general/notes");
    }

    #[test]
    fn unsafe_paths_are_refused() {
        for path in [
            "",
            "memories",
            "/etc",
            "/memoriesx",
            "/memories/../etc",
            "/memories/general/%2e%2e/x.md",
            "/memories/general/notes%2fx.md",
            "/memories/general/notes%252fx.md",
            "/memories/general/notes\\x.md",
            "/memories/general/notes%5cx.md",
            "/memories/general//x.md",
            "/memories/general/notes/%00.md",
            "/memories/general/%ff/x.md",
            "/memories/general/x.md",
            "/memories/general/a/b/c/d/x.md",
            "/memories/general/Notes/x.md",
            "/memories/other/notes/x.md",
            "/memories/projects/general/notes/x.md",
        ] {
            let error = Place::parse(path).unwrap_err();
            assert!(error.message.starts_with("Error: Use a valid path under /memories."), "{path}");
        }
    }

    #[test]
    fn names() {
        assert!(check_namespace("notes/2026.q1").is_ok());
        for bad in ["", "Bad Space", "a/b/c/d", "/a", "a/", "a.b", "notes/x.md"] {
            assert!(check_namespace(bad).is_err(), "{bad}");
        }
        assert!(check_key("retry.v2").is_ok());
        assert!(check_key("mem_17668000000001a2b3c4d").is_err());
        assert_eq!(Scope::parse(" Project:Atlas ").unwrap(), Scope::Project("atlas".into()));
        assert!(Scope::parse("atlas").is_err() && Scope::parse("project:general").is_err());
    }
}
