//! Version 1 files: detection and conversion to version 2.

use super::{error, tree};
use crate::Result;
use serde_json::{Map, Value, json};

const OLD_KEYS: [&str; 3] = ["origins", "destinations", "slack"];

/// Merges the overlay over the base file and returns version 2 form.
pub fn combine(base: Option<Value>, overlay: Option<Value>) -> Result<Value> {
    let over = overlay.unwrap_or_else(|| json!({}));
    let over_version = stated(&over)?.or(implied(&over));
    let Some(mut base) = base else {
        return convert_if(over_version.unwrap_or(2), over);
    };
    let base_version = stated(&base)?.or(implied(&base)).unwrap_or(1);
    match (base_version, over_version) {
        (2, Some(1)) => Err(error("The overlay is in version 1 form but the configuration file is version 2.")),
        (1, Some(2)) => {
            base = convert(base)?;
            tree::merge(&mut base, over);
            Ok(base)
        }
        (version, _) => {
            tree::merge(&mut base, over);
            convert_if(version, base)
        }
    }
}

/// The version 2 form of a file for `config migrate`. Version 2 input is returned unchanged.
pub fn migrate(text: &str) -> Result<String> {
    let root = tree::parse(text, "The configuration file")?;
    if stated(&root)?.or(implied(&root)).unwrap_or(1) == 2 {
        return Ok(text.to_string());
    }
    let out = convert(root)?;
    serde_yaml_ng::to_string(&out).map_err(|_| error("The converted configuration cannot be written as YAML."))
}

fn stated(root: &Value) -> Result<Option<u64>> {
    match root.get("version") {
        None => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n @ (1 | 2)) => Ok(Some(n)),
            _ => Err(error("version must be 1 or 2.")),
        },
    }
}

fn implied(root: &Value) -> Option<u64> {
    if root.get("blocks").is_some() { Some(2) } else { OLD_KEYS.iter().any(|k| root.get(k).is_some()).then_some(1) }
}

fn convert_if(version: u64, root: Value) -> Result<Value> {
    if version == 1 { convert(root) } else { Ok(root) }
}

fn section(root: &mut Map<String, Value>, key: &str) -> Result<Option<Map<String, Value>>> {
    match root.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(error(format!("{key} must be a mapping."))),
    }
}

fn convert(root: Value) -> Result<Value> {
    let Value::Object(mut root) = root else { return Err(error("The configuration must be a mapping.")) };
    let origins = section(&mut root, "origins")?;
    let destinations = section(&mut root, "destinations")?;
    let slack = section(&mut root, "slack")?;
    root.insert("version".into(), 2.into());
    if origins.is_none() && destinations.is_none() && slack.is_none() {
        return Ok(root.into());
    }

    let mut blocks = Map::new();
    let mcp_off = origins.as_ref().is_some_and(|o| !o.contains_key("mcp"));
    for (side, entries) in [("origins", origins), ("destinations", destinations)] {
        for (name, settings) in entries.unwrap_or_default() {
            add_side(&mut blocks, side, name, settings)?;
        }
    }
    if mcp_off {
        blocks.insert("mcp".into(), json!({"enabled": false}));
    }
    if let Some(slack) = slack {
        add_slack(&mut blocks, slack)?;
    } else if let Some(Value::Object(block)) = blocks.get_mut("slack") {
        lift_projects(block)?;
        block.insert("engine".into(), false.into());
    }
    if let Some(Value::Object(old)) = root.remove("blocks") {
        let mut merged = Value::Object(blocks);
        tree::merge(&mut merged, old.into());
        root.insert("blocks".into(), merged);
    } else {
        root.insert("blocks".into(), blocks.into());
    }
    Ok(root.into())
}

fn add_side(blocks: &mut Map<String, Value>, side: &str, name: String, settings: Value) -> Result<()> {
    let settings = match settings {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => return Err(error(format!("{side}.{name} must be a mapping."))),
    };
    let off = |v: Option<&Value>| v.and_then(|v| v.get("enabled")) == Some(&Value::Bool(false));
    let settings = Value::Object(settings);
    let disabled = off(Some(&settings)) || off(blocks.get(&name));
    let slot = blocks.entry(name).or_insert_with(|| json!({}));
    tree::merge(slot, settings);
    if disabled {
        slot["enabled"] = false.into();
    }
    Ok(())
}

fn add_slack(blocks: &mut Map<String, Value>, slack: Map<String, Value>) -> Result<()> {
    let slot = blocks.entry("slack").or_insert_with(|| json!({}));
    let Value::Object(block) = slot else { return Err(error("blocks.slack must be a mapping.")) };
    lift_projects(block)?;
    for (key, value) in slack {
        if block.contains_key(&key) {
            return Err(error(format!("slack.{key} is also set for Slack under origins or destinations; keep one.")));
        }
        block.insert(key, value);
    }
    Ok(())
}

/// Moves `workspaces.<label>.project` to `workspace_projects.<label>`.
fn lift_projects(block: &mut Map<String, Value>) -> Result<()> {
    let Some(Value::Object(workspaces)) = block.get_mut("workspaces") else { return Ok(()) };
    let mut projects = Map::new();
    for (label, settings) in workspaces.iter_mut() {
        if let Some(project) = settings.as_object_mut().and_then(|s| s.remove("project")) {
            projects.insert(label.clone(), project);
        }
    }
    workspaces.retain(|_, s| !(s.is_null() || s.as_object().is_some_and(Map::is_empty)));
    if workspaces.is_empty() {
        block.remove("workspaces");
    }
    if !projects.is_empty() {
        tree::merge(block.entry("workspace_projects").or_insert_with(|| json!({})), projects.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v1(root: Value) -> Value {
        combine(Some(root), None).unwrap()
    }

    #[test]
    fn versions_are_detected() {
        assert_eq!(
            v1(json!({"public_url": "https://a.example"})),
            json!({"public_url": "https://a.example", "version": 2})
        );
        assert_eq!(combine(None, None).unwrap(), json!({}));
        assert_eq!(v1(json!({"blocks": {}})), json!({"blocks": {}}));
        for bad in [json!(3), json!("2"), json!(null), json!(true)] {
            assert_eq!(combine(Some(json!({"version": bad})), None).unwrap_err().message, "version must be 1 or 2.");
        }
    }

    #[test]
    fn origins_and_destinations_become_blocks() {
        let got = v1(json!({
            "turn_cap": 5,
            "origins": {"github": {"a": 1, "enabled": false}, "mcp": null},
            "destinations": {"github": {"b": 2, "enabled": true}, "capy": {}},
        }));
        assert_eq!(got["blocks"], json!({"github": {"a": 1, "enabled": false, "b": 2}, "mcp": {}, "capy": {}}));
        assert_eq!(got["turn_cap"], 5);
        assert!(got.get("origins").is_none());
    }

    #[test]
    fn mcp_follows_the_origins_section() {
        assert_eq!(v1(json!({"origins": {"github": {}}}))["blocks"]["mcp"], json!({"enabled": false}));
        assert!(v1(json!({"destinations": {"capy": {}}}))["blocks"].get("mcp").is_none());
    }

    #[test]
    fn slack_section_joins_its_block() {
        let got = v1(json!({
            "origins": {"slack": {"workspaces": {"acme": {"project": "web"}}}},
            "slack": {"workspaces": {"acme": {"team_id": "T123"}}},
        }));
        let slack = &got["blocks"]["slack"];
        assert_eq!(slack["workspace_projects"], json!({"acme": "web"}));
        assert_eq!(slack["workspaces"]["acme"], json!({"team_id": "T123"}));
        assert!(slack.get("engine").is_none());
        assert_eq!(v1(json!({"origins": {"slack": {}}}))["blocks"]["slack"], json!({"engine": false}));
        let twice = json!({"destinations": {"slack": {"agents": {}}}, "slack": {"agents": {}}});
        assert!(combine(Some(twice), None).unwrap_err().message.contains("slack.agents"));
    }

    #[test]
    fn overlays_of_either_version() {
        let base = json!({"origins": {"mcp": {}, "github": {"a": 1}}});
        let got = combine(Some(base.clone()), Some(json!({"blocks": {"github": {"a": 2}}}))).unwrap();
        assert_eq!(got["blocks"], json!({"mcp": {}, "github": {"a": 2}}));
        let got = combine(Some(base), Some(json!({"origins": {"github": {"b": 3}}}))).unwrap();
        assert_eq!(got["blocks"]["github"], json!({"a": 1, "b": 3}));
        assert!(combine(Some(json!({"blocks": {}})), Some(json!({"origins": {}}))).is_err());
        assert_eq!(combine(None, Some(json!({"slack": {"x": 1}}))).unwrap()["blocks"]["slack"], json!({"x": 1}));
    }

    #[test]
    fn migrate_keeps_version_2_text() {
        let text = "# mine\nversion: 2\nblocks: {}\n";
        assert_eq!(migrate(text).unwrap(), text);
        let out = migrate("origins:\n  mcp: {}\n").unwrap();
        assert_eq!(tree::parse(&out, "f").unwrap(), json!({"version": 2, "blocks": {"mcp": {}}}));
    }
}
