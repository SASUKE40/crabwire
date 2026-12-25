//! Finding, reading and merging YAML files.

use super::{
    env::{self, Env},
    error, v1, warn_once,
};
use crate::Result;
use serde_json::{Map, Value};
use serde_yaml_ng::Value as Yaml;
use std::path::{Path, PathBuf};

const NAMES: [&str; 2] = ["crabwire.yaml", "switchboard.yaml"];

/// The configuration file in use: the instance's own, then `CRABWIRE_CONFIG`, then the usual places.
pub fn find(dir: Option<&Path>, env: &Env, cwd: &Path) -> Result<Option<PathBuf>> {
    let in_dir = |dir: &Path| NAMES.iter().map(|n| dir.join("config").join(n)).find(|p| p.is_file());
    let found = if let Some(dir) = dir {
        in_dir(dir)
    } else if let Some(named) = env::get(env, "CRABWIRE_CONFIG") {
        let path = cwd.join(super::expand_home(named, env));
        if !path.is_file() {
            return Err(error("CRABWIRE_CONFIG names a file that does not exist."));
        }
        Some(path)
    } else {
        in_dir(cwd).or_else(|| in_dir(Path::new("/")))
    };
    if let Some(path) = found.as_ref().filter(|p| p.ends_with("switchboard.yaml")) {
        warn_once(format!("{} has an old name; rename it to crabwire.yaml.", path.display()));
    }
    Ok(found)
}

/// The base file with its overlay merged over it, in version 2 form.
pub fn load(file: Option<&Path>, dir: &Path, env: &Env) -> Result<Value> {
    let overlay = match env::get(env, "CRABWIRE_OVERLAY") {
        Some(named) => {
            let path = dir.join(super::expand_home(named, env));
            if !path.is_file() {
                return Err(error("CRABWIRE_OVERLAY names a file that does not exist."));
            }
            Some(path)
        }
        None => Some(file.map_or_else(|| dir.join("config/local.yaml"), |f| f.with_file_name("local.yaml")))
            .filter(|p| p.is_file()),
    };
    let base = file.map(read).transpose()?;
    let overlay = overlay.as_deref().map(read).transpose()?;
    v1::combine(base, overlay)
}

fn read(path: &Path) -> Result<Value> {
    let name = path.display().to_string();
    let raw = std::fs::read(path).map_err(|e| error(format!("Cannot read {name}: {}.", e.kind())))?;
    let text = String::from_utf8(raw).map_err(|_| error(format!("{name} is not UTF-8 text.")))?;
    parse(&text, &name)
}

/// Parses a YAML mapping. Errors give a position, never file content.
pub fn parse(text: &str, name: &str) -> Result<Value> {
    let bad = |e: serde_yaml_ng::Error| {
        let place = e.location().map(|l| format!(" (line {}, column {})", l.line(), l.column())).unwrap_or_default();
        error(format!("{name} is not valid YAML{place}."))
    };
    if text.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')) {
        return Ok(Value::Object(Map::new()));
    }
    let mut yaml: Yaml = serde_yaml_ng::from_str(text).map_err(bad)?;
    yaml.apply_merge().map_err(bad)?;
    match to_json(yaml).ok_or_else(|| error(format!("{name} holds a key or number that crabwire cannot use.")))? {
        Value::Null => Ok(Value::Object(Map::new())),
        root @ Value::Object(_) => Ok(root),
        _ => Err(error(format!("{name} must be a mapping of keys to values."))),
    }
}

/// `None` for values JSON cannot hold: infinite numbers and keys that are not scalars.
fn to_json(yaml: Yaml) -> Option<Value> {
    Some(match yaml {
        Yaml::Null => Value::Null,
        Yaml::Bool(b) => b.into(),
        Yaml::Number(n) => match (n.as_u64(), n.as_i64()) {
            (Some(n), _) => n.into(),
            (_, Some(n)) => n.into(),
            _ => serde_json::Number::from_f64(n.as_f64()?)?.into(),
        },
        Yaml::String(s) => s.into(),
        Yaml::Sequence(items) => items.into_iter().map(to_json).collect::<Option<Vec<_>>>()?.into(),
        Yaml::Mapping(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let key = match k {
                    Yaml::String(s) => s,
                    Yaml::Bool(b) => b.to_string(),
                    Yaml::Number(n) => n.to_string(),
                    _ => return None,
                };
                out.insert(key, to_json(v)?);
            }
            out.into()
        }
        Yaml::Tagged(t) => to_json(t.value)?,
    })
}

/// Merges mappings key by key at every depth; any other value of `over` replaces the one in `base`.
pub fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, over) => *base = over,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlay_values_replace_all_but_maps() {
        let mut base = json!({"a": {"x": 1, "y": {"z": 2}}, "l": [1, 2], "m": {"k": 1}});
        merge(&mut base, json!({"a": {"y": {"w": 3}}, "l": [9], "m": null, "n": 4}));
        assert_eq!(base, json!({"a": {"x": 1, "y": {"z": 2, "w": 3}}, "l": [9], "m": null, "n": 4}));
    }

    #[test]
    fn yaml_errors_hold_no_content() {
        for text in [
            "token: 'sk-secret-value",
            "a: [sk-secret-value\nb: }",
            "- sk-secret-value",
            "sk-secret-value",
            "a: 1\na: 2",
        ] {
            let e = parse(text, "crabwire.yaml").unwrap_err();
            assert!(!e.message.contains("secret"), "{}", e.message);
            assert_eq!(e.status, 400);
        }
    }

    #[test]
    fn yaml_becomes_json() {
        assert_eq!(parse("", "f").unwrap(), json!({}));
        assert_eq!(parse("# only a comment\n", "f").unwrap(), json!({}));
        let text = "d: &d {a: 1}\nm: {<<: *d, b: off}\n1: x\nn: -2\nf: 1.5\n";
        assert_eq!(
            parse(text, "f").unwrap(),
            json!({"d": {"a": 1}, "m": {"b": "off", "a": 1}, "1": "x", "n": -2, "f": 1.5})
        );
        assert!(parse("a: .inf", "f").is_err());
        assert!(parse("? [a, b]\n: c", "f").is_err());
    }
}
