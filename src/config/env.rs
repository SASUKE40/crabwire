//! Process environment, `.env` files and the older `SWITCHBOARD_*` names.

use super::{error, warn_once};
use crate::Result;
use regex::Regex;
use std::{collections::BTreeMap, path::Path, sync::LazyLock, sync::OnceLock};

pub type Env = BTreeMap<String, String>;

const OLD_PREFIX: &str = "SWITCHBOARD_";

/// The process environment as it was on the first call. Values that are not UTF-8 are left out.
pub fn process() -> Env {
    static SNAPSHOT: OnceLock<Env> = OnceLock::new();
    SNAPSHOT
        .get_or_init(|| {
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
        })
        .clone()
}

/// Trimmed value; blank counts as not set.
pub fn get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

/// Process values over those of `<dir>/.env`. `PORT` from the file counts only when nothing else names a port.
pub fn gather(process: &Env, dir: Option<&Path>) -> Result<Env> {
    let process = with_new_names(process.clone());
    let Some(dir) = dir else { return Ok(process) };
    let mut out = with_new_names(read_file(&dir.join(".env"))?);
    let port_from_file = get(&process, "PORT").is_none();
    out.extend(process.into_iter().filter(|(k, v)| !v.trim().is_empty() || k == "CRABWIRE_SETUP_CODE"));
    if port_from_file && get(&out, "CRABWIRE_PORT").is_some() {
        out.remove("PORT");
    }
    Ok(out)
}

fn read_file(path: &Path) -> Result<Env> {
    match std::fs::read(path) {
        Ok(raw) => {
            let text = String::from_utf8(raw).map_err(|_| error(format!("{} is not UTF-8 text.", path.display())))?;
            parse(&text)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Env::new()),
        Err(e) => Err(error(format!("Cannot read {}: {}.", path.display(), e.kind()))),
    }
}

/// Copies each `SWITCHBOARD_X` to `CRABWIRE_X` where the new name is not set.
fn with_new_names(mut env: Env) -> Env {
    let old: Vec<(String, String)> = env
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .filter_map(|(k, v)| Some((format!("CRABWIRE_{}", k.strip_prefix(OLD_PREFIX)?), v.clone())))
        .collect();
    for (name, value) in old {
        // An empty setup code is a mistake to report, not an absent value.
        let set = if name == "CRABWIRE_SETUP_CODE" { env.contains_key(&name) } else { get(&env, &name).is_some() };
        // Any new name for the data directory goes before any old one.
        let shadowed = name == "CRABWIRE_DATA_DIR" && get(&env, "CRABWIRE_DATA").is_some();
        if !set && !shadowed {
            let old_name = name.replacen("CRABWIRE_", OLD_PREFIX, 1);
            warn_once(format!("{old_name} is an old name; use {name} instead."));
            env.insert(name, value);
        }
    }
    env
}

/// Parses a `.env` file. Errors name the line number only, never its content.
pub fn parse(text: &str) -> Result<Env> {
    static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z_0-9]*$").unwrap());
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+#").unwrap());
    let mut out = Env::new();
    for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || error(format!("Invalid .env assignment on line {}.", n + 1));
        let line = match line.strip_prefix("export") {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => line,
        };
        let (key, raw) = line.split_once('=').filter(|(k, _)| KEY.is_match(k)).ok_or_else(bad)?;
        let value = if raw.trim_start().starts_with(['"', '\'']) {
            let mut words = shlex::split(raw).ok_or_else(bad)?;
            let word = words.pop().filter(|_| words.is_empty());
            word.ok_or_else(bad)?
        } else {
            let end = COMMENT.find(raw).map_or(raw.len(), |m| m.start());
            raw[..end].trim().to_string()
        };
        out.insert(key.to_string(), value);
    }
    Ok(out)
}

/// A line that [`parse`] reads back as `value`.
pub fn line(name: &str, value: &str) -> Result<String> {
    let quoted = shlex::try_quote(value).ok().filter(|q| !q.contains(['\n', '\r']));
    let quoted = quoted.ok_or_else(|| error(format!("{name} must be a single line of text.")))?;
    Ok(format!("{name}={quoted}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn parses_shell_like_lines() {
        let got = parse(
            "\u{feff}# note\n\nexport A=1\r\nB=\"x # y\"\nC=x # y\nD='a b' # why\nE=\nF=#x\nG= # none\nH=a$B\nA=2\nI=k=v\r\n",
        )
        .unwrap();
        let want = [
            ("A", "2"),
            ("B", "x # y"),
            ("C", "x"),
            ("D", "a b"),
            ("E", ""),
            ("F", "#x"),
            ("G", ""),
            ("H", "a$B"),
            ("I", "k=v"),
        ];
        assert_eq!(got, env(&want));
    }

    #[test]
    fn errors_name_the_line_and_nothing_else() {
        for bad in ["A='unterminated-secret", "1A=x", "no assignment", "A=\"a\" b", "A B=1", "=x"] {
            let e = parse(&format!("OK=1\n{bad}\n")).unwrap_err();
            assert_eq!(e.message, "Invalid .env assignment on line 2.", "{bad}");
            assert_eq!(e.status, 400);
        }
    }

    #[test]
    fn written_lines_read_back() {
        for value in ["abc123", "with space # and 'quotes' \"x\"", "$HOME", ""] {
            assert_eq!(parse(&line("K", value).unwrap()).unwrap()["K"], value);
        }
        assert!(line("K", "two\nlines").is_err());
    }

    #[test]
    fn process_beats_file_and_new_names_beat_old() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "CRABWIRE_HOST=file\nPORT=1\nCRABWIRE_KEY_A=file\nEMPTY=file\n")
            .unwrap();
        let process = env(&[
            ("SWITCHBOARD_HOST", "old-process"),
            ("CRABWIRE_PORT", "2"),
            ("CRABWIRE_X", "new"),
            ("SWITCHBOARD_X", "old"),
            ("EMPTY", ""),
        ]);
        let got = gather(&process, Some(dir.path())).unwrap();
        assert_eq!(got["CRABWIRE_HOST"], "old-process");
        assert_eq!(got["CRABWIRE_X"], "new");
        assert_eq!(got["EMPTY"], "file");
        assert_eq!(get(&got, "PORT"), None, "CRABWIRE_PORT of the process wins over PORT of the file");
        assert_eq!(get(&gather(&env(&[]), Some(dir.path())).unwrap(), "PORT"), Some("1"));
        assert!(!gather(&process, None).unwrap().contains_key("CRABWIRE_KEY_A"));
    }

    #[test]
    fn data_directory_names_keep_their_order() {
        let got = with_new_names(env(&[("CRABWIRE_DATA", "/new"), ("SWITCHBOARD_DATA_DIR", "/old")]));
        assert_eq!(got.get("CRABWIRE_DATA_DIR"), None);
        assert_eq!(
            with_new_names(env(&[("CRABWIRE_SETUP_CODE", ""), ("SWITCHBOARD_SETUP_CODE", "x")]))["CRABWIRE_SETUP_CODE"],
            ""
        );
    }
}
