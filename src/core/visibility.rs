//! Private or shared: what people other than the owner can reach.

use super::{access, audit, modes, projects, routes, targets};
use crate::{Error, Result, app::SharedApp, bus::Event, types::*, util};
use regex::Regex;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS visibility (
    resource TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at REAL NOT NULL
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["visibility_list", "visibility_set"];

const KINDS: [&str; 5] = ["target", "channel", "memory", "route", "tool"];

static RESOURCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(target|channel|memory|route|tool):\S+$").unwrap());
static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[UWB][A-Z0-9]{2,}|workspace:[a-z0-9][a-z0-9_-]*|[a-z][a-z0-9-]*:-?[0-9]{1,24})$").unwrap()
});

fn kind_of(resource: &str) -> &str {
    resource.split(':').next().unwrap_or_default()
}

fn resource_name(text: &str) -> Result<String> {
    let name = text.trim().to_lowercase();
    if RESOURCE.is_match(&name) {
        Ok(name)
    } else {
        Err(Error::invalid(format!("'{text}' is not a resource: use one of {} followed by :<name>", KINDS.join(", "))))
    }
}

/// `"private"`, `"shared"` or a list of sender entries, from any accepted spelling.
fn clean(kind: &str, value: &Value) -> Result<Value> {
    let value = match value {
        Value::Null | Value::Bool(false) => json!("private"),
        Value::Bool(true) => json!("shared"),
        Value::String(s) if matches!(s.trim(), "private" | "shared") => s.trim().into(),
        Value::Array(list) if list.is_empty() => json!("private"),
        Value::Array(list) => {
            let mut out: Vec<Value> = vec![];
            for item in list {
                let entry = item.as_str().unwrap_or_default().trim();
                if !ENTRY.is_match(entry) {
                    return Err(Error::invalid(format!(
                        "{item} is not a sender: use a Slack id, workspace:<label> or <platform>:<number>"
                    )));
                }
                if !out.iter().any(|v| v == entry) {
                    out.push(entry.into());
                }
            }
            out.into()
        }
        _ => return Err(Error::invalid("Visibility is 'private', 'shared' or a list of senders")),
    };
    if kind == "tool" && value != "private" {
        return Err(Error::invalid("Tools are always private; they cannot be shared"));
    }
    Ok(value)
}

/// Refuses a configuration whose `visibility` section has bad names or values, or shares a tool.
pub fn check_config(root: &Value) -> Result<()> {
    let section = |name: &str| root["visibility"][name].as_object().into_iter().flatten();
    for (kind, value) in section("defaults") {
        let at = |e: Error| Error::invalid(format!("visibility.defaults.{kind}: {}", e.message));
        if !KINDS.contains(&kind.as_str()) {
            return Err(at(Error::invalid(format!("unknown kind; use one of {}", KINDS.join(", ")))));
        }
        clean(kind, value).map_err(at)?;
    }
    for (name, value) in section("resources") {
        let at = |e: Error| Error::invalid(format!("visibility.resources.{name}: {}", e.message));
        clean(kind_of(&resource_name(name).map_err(at)?), value).map_err(at)?;
    }
    Ok(())
}

/// Rules from the config file. An unusable value counts as private.
fn configured(app: &SharedApp) -> BTreeMap<String, Value> {
    let map = app.cfg.get("visibility.resources").and_then(Value::as_object);
    map.into_iter()
        .flatten()
        .filter_map(|(name, v)| {
            let name = resource_name(name).ok()?;
            let value = clean(kind_of(&name), v).unwrap_or_else(|_| "private".into());
            Some((name, value))
        })
        .collect()
}

fn default_of(app: &SharedApp, kind: &str) -> Value {
    let value = app.cfg.get("visibility.defaults").and_then(|d| d.get(kind)).unwrap_or(&Value::Null);
    clean(kind, value).unwrap_or_else(|_| "private".into())
}

fn stored(app: &SharedApp, resource: &str) -> Result<Option<Value>> {
    let text: Option<String> = app.store.with(|c| {
        Ok(c.query_row("SELECT value FROM visibility WHERE resource=?1", [resource], |r| r.get(0)).optional()?)
    })?;
    Ok(text.map(|t| serde_json::from_str(&t).unwrap_or_else(|_| "private".into())))
}

/// `"private"`, `"shared"` or a list of sender entries, for the first name with an explicit rule, else the default.
pub fn rule(app: &SharedApp, names: &[String]) -> Result<Value> {
    let names: Vec<String> = names.iter().map(|n| n.trim().to_lowercase()).collect();
    if names.is_empty() || names.iter().any(|n| kind_of(n) == "tool") {
        return Ok("private".into());
    }
    let config = configured(app);
    for name in &names {
        if let Some(value) = stored(app, name)?.or_else(|| config.get(name).cloned()) {
            return Ok(value);
        }
    }
    Ok(default_of(app, kind_of(&names[0])))
}

/// True when the sender may reach the resource known under these names (`target:<slug>`, `channel:<space>/<id>`...).
pub fn allows(app: &SharedApp, sender: &Sender, names: &[String]) -> Result<bool> {
    if sender.trust == Trust::Owner {
        return Ok(true);
    }
    Ok(match rule(app, names)? {
        Value::String(s) => s == "shared",
        Value::Array(list) => {
            let space = format!("workspace:{}", sender.space.to_lowercase());
            list.iter().any(|v| *v == sender.id.as_str() || *v == space.as_str())
        }
        _ => false,
    })
}

/// Names a target's rule may be stored under: the slug a sender typed, then its other slugs, then its address.
pub fn target_names(target: &Target, typed: Option<&str>) -> Vec<String> {
    let typed = typed.map(str::to_lowercase).filter(|t| target.slugs.contains(t));
    let mut out: Vec<String> = typed.iter().chain(&target.slugs).map(|s| format!("target:{s}")).collect();
    if out.is_empty() || target.block == "project" {
        out.push(format!("target:{}", target.address.to_lowercase()));
    }
    let mut seen = BTreeSet::new();
    out.retain(|n| seen.insert(n.clone()));
    out
}

/// Sets or, with `None`, removes a stored rule without the tool's checks (blocks manage their own channels).
pub fn put(app: &SharedApp, resource: &str, value: Option<Value>) -> Result<()> {
    let name = resource_name(resource)?;
    let value = value.map(|v| clean(kind_of(&name), &v)).transpose()?;
    app.store.with(|c| {
        match value {
            Some(v) => c.execute(
                "INSERT INTO visibility VALUES (?1,?2,?3)
                 ON CONFLICT (resource) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                params![name, v.to_string(), util::now()],
            )?,
            None => c.execute("DELETE FROM visibility WHERE resource=?1", [&name])?,
        };
        Ok(())
    })?;
    app.bus.emit(Event::Changed { topic: "visibility" });
    Ok(())
}

/// Stored overrides as `(resource, value)`.
pub fn overrides(app: &SharedApp) -> Result<Vec<(String, Value)>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT resource, value FROM visibility ORDER BY resource")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (name, value) = row?;
            Ok((name, serde_json::from_str(&value).unwrap_or_else(|_| "private".into())))
        })
        .collect()
    })
}

/// Moves the rules of a project that gets a new slug. Runs inside the caller's transaction.
pub(super) fn rename_project(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename(tx, ["target:", "target:project:", "memory:project:"], from, to)
}

pub(super) fn remove_project(tx: &Transaction, slug: &str) -> Result<()> {
    let names = [format!("target:project:{slug}"), format!("memory:project:{slug}")];
    tx.execute("DELETE FROM visibility WHERE resource IN (?1, ?2)", names)?;
    Ok(())
}

fn rename(tx: &Transaction, prefixes: [&str; 3], from: &str, to: &str) -> Result<()> {
    for prefix in prefixes {
        let names = [format!("{prefix}{from}"), format!("{prefix}{to}")];
        tx.execute("UPDATE OR REPLACE visibility SET resource=?2 WHERE resource=?1", names)?;
    }
    Ok(())
}

/// Every resource that exists now, whether or not it has a rule.
async fn known(app: &SharedApp, who: &Caller) -> Result<BTreeSet<String>> {
    let mut out: BTreeSet<String> = ["memory:general".to_string()].into();
    for target in targets::all(app, false).await?.0 {
        out.extend(target_names(&target, None));
    }
    // An agent that has not connected yet is in no list, but can have a rule.
    out.extend(super::agents::known(app)?.iter().map(|name| format!("target:agent:{name}")));
    for project in projects::all(app, true)? {
        out.extend(project["scope"].as_str().map(|s| format!("memory:{s}")));
    }
    out.extend(routes::list(app)?.iter().map(|r| format!("route:{}", r["id"])));
    if let Ok(status) = modes::call(app, who, "modes_status", json!({})).await {
        for row in status.structured["spaces"].as_array().into_iter().flatten() {
            out.extend(channel_name(row));
        }
    }
    Ok(out)
}

/// Resource of a `modes_status` row. A space that is itself one channel is listed under its block.
fn channel_name(row: &Value) -> Option<String> {
    let text = |key: &str| row[key].as_str().filter(|s| !s.is_empty() && !s.contains(char::is_whitespace));
    let (space, channel) = (text("space")?, text("channel")?);
    let parent = if space == channel { text("block")? } else { space };
    Some(format!("channel:{parent}/{channel}").to_lowercase())
}

async fn listing(app: &SharedApp, who: &Caller) -> Result<Value> {
    let (stored, config): (BTreeMap<_, _>, _) = (overrides(app)?.into_iter().collect(), configured(app));
    let mut names = known(app, who).await?;
    names.extend(stored.keys().chain(config.keys()).cloned());
    let rows: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let kind = kind_of(&name).to_string();
            let (value, source) = match (stored.get(&name), config.get(&name)) {
                (Some(v), _) => (v.clone(), "override"),
                (None, Some(v)) => (v.clone(), "config"),
                (None, None) => (default_of(app, &kind), "default"),
            };
            json!({"resource": name, "visibility": value, "source": source, "fixed": kind == "tool"})
        })
        .collect();
    let defaults: Value = KINDS.iter().map(|k| (k.to_string(), default_of(app, k))).collect();
    Ok(json!({"defaults": defaults, "resources": rows}))
}

#[derive(Deserialize)]
struct SetArgs {
    resource: String,
    visibility: Value,
}

async fn set(app: &SharedApp, who: &Caller, a: SetArgs) -> Result<Value> {
    let name = resource_name(&a.resource)?;
    let value = clean(kind_of(&name), &a.visibility)?;
    let out = json!({"resource": name, "visibility": value});
    if kind_of(&name) == "tool" {
        return Ok(out);
    }
    let ruled = stored(app, &name)?.is_some() || configured(app).contains_key(&name);
    if !ruled && !known(app, who).await?.contains(&name) {
        return Err(Error::not_found(format!("There is no resource '{name}'. See visibility_list.")));
    }
    let entry = audit::Entry::by(who, "visibility", "visibility_set").target(&name).outcome("ok", value.to_string());
    put(app, &name, Some(value))?;
    audit::record(app, entry);
    Ok(out)
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    access::require_owner(who)?;
    Ok(match tool {
        "visibility_list" => listing(app, who).await?,
        "visibility_set" => set(app, who, crate::types::args(args)?).await?,
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

/// Moves this module's rows when an agent is renamed. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename(tx, ["target:", "target:agent:", "memory:agent:"], from, to)
}

/// True when the config file has a rule about this agent, which a rename would leave behind.
pub(super) fn names_agent(app: &SharedApp, agent: &str) -> bool {
    let rules = configured(app);
    ["target:", "target:agent:", "memory:agent:"].iter().any(|prefix| rules.contains_key(&format!("{prefix}{agent}")))
}

#[cfg(test)]
mod tests {
    use super::{super::targets::fake::*, *};

    fn setup(visibility: Value) -> SharedApp {
        let rows = vec![row("captain", "c1", "One", &["one", "uno"])];
        let (app, _) = app(json!({"visibility": visibility}), vec![block("alpha", rows)]);
        projects::create(&app, &owner(), "web", "Web", "", Value::Null, false).unwrap();
        app
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn sender(id: &str, space: &str) -> Sender {
        Sender {
            id: id.into(),
            name: "Dana".into(),
            block: "alpha".into(),
            space: space.into(),
            place: String::new(),
            trust: Trust::External,
            is_bot: false,
        }
    }

    #[test]
    fn precedence_and_aliases() {
        let app = setup(json!({
            "defaults": {"target": true},
            "resources": {"target:One": "private", "channel:acme/#general": "shared"},
        }));
        check_config(&app.cfg.root).unwrap();
        assert_eq!(rule(&app, &names(&["target:one"])).unwrap(), "private");
        assert_eq!(rule(&app, &names(&["target:other"])).unwrap(), "shared");
        assert_eq!(rule(&app, &names(&["channel:acme/c1"])).unwrap(), "private");
        assert_eq!(rule(&app, &names(&["channel:acme/C1", "channel:acme/#general"])).unwrap(), "shared");
        put(&app, "channel:acme/C1", Some(json!(false))).unwrap();
        assert_eq!(rule(&app, &names(&["channel:acme/C1", "channel:acme/#general"])).unwrap(), "private");
        put(&app, "target:one", Some(json!("shared"))).unwrap();
        assert_eq!(rule(&app, &names(&["target:one"])).unwrap(), "shared");
        put(&app, "target:one", None).unwrap();
        assert_eq!(rule(&app, &names(&["target:one"])).unwrap(), "private");
        assert_eq!(rule(&app, &[]).unwrap(), "private");
    }

    #[test]
    fn senders_are_matched_by_id_or_space() {
        let app = setup(Value::Null);
        let one = names(&["target:one"]);
        let allows = |id, space| allows(&app, &sender(id, space), &one).unwrap();
        assert!(!allows("telegram:42", "acme"));
        put(&app, "target:one", Some(json!(["telegram:42", "workspace:acme", "U0123"]))).unwrap();
        assert!(allows("telegram:42", "x") && allows("telegram:7", "Acme") && allows("U0123", "x"));
        assert!(!allows("telegram:4", "x") && !allows("", ""));
        put(&app, "target:one", Some(json!([]))).unwrap();
        assert!(!allows("telegram:42", "acme"));
        let owner = Sender { trust: Trust::Owner, ..sender("telegram:1", "x") };
        assert!(super::allows(&app, &owner, &one).unwrap());
    }

    #[test]
    fn config_is_checked() {
        for bad in [
            json!({"defaults": {"tool": "shared"}}),
            json!({"defaults": {"people": "shared"}}),
            json!({"resources": {"tool:send": "shared"}}),
            json!({"resources": {"target:x": "public"}}),
            json!({"resources": {"target:x": ["someone"]}}),
            json!({"resources": {"x": "shared"}}),
        ] {
            assert!(check_config(&json!({"visibility": bad})).is_err(), "{bad}");
        }
        let app = setup(json!({"defaults": {"target": "public"}, "resources": {"tool:send": "shared"}}));
        assert_eq!(rule(&app, &names(&["target:x"])).unwrap(), "private");
        assert_eq!(rule(&app, &names(&["tool:send"])).unwrap(), "private");
    }

    #[tokio::test]
    async fn listing_has_every_resource_with_its_source() {
        let app = setup(json!({"resources": {"target:uno": ["U0123"], "tool:send": "private"}}));
        routes::set(&app, &owner(), json!({"target": "alpha:captain:c1"})).unwrap();
        put(&app, "channel:webhook/ci", Some("shared".into())).unwrap();
        let out = call(&app, &owner(), "visibility_list", json!({})).await.unwrap().structured;
        assert_eq!(
            out["defaults"].to_string(),
            r#"{"target":"private","channel":"private","memory":"private","route":"private","tool":"private"}"#
        );
        let rows: Vec<String> = out["resources"].as_array().unwrap().iter().map(Value::to_string).collect();
        assert!(rows.is_sorted());
        for want in [
            r#"{"resource":"channel:webhook/ci","visibility":"shared","source":"override","fixed":false}"#,
            r#"{"resource":"memory:general","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"memory:project:web","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"route:1","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"target:one","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"target:uno","visibility":["U0123"],"source":"config","fixed":false}"#,
            r#"{"resource":"target:project:web","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"target:web","visibility":"private","source":"default","fixed":false}"#,
            r#"{"resource":"tool:send","visibility":"private","source":"config","fixed":true}"#,
        ] {
            assert!(rows.iter().any(|r| r == want), "{want}");
        }
    }

    #[test]
    fn channels_are_named_after_their_space() {
        let name =
            |space: &str, channel: &str| channel_name(&json!({"block": "github", "space": space, "channel": channel}));
        assert_eq!(name("acme/app", "acme/app").unwrap(), "channel:github/acme/app");
        assert_eq!(name("acme", "C012").unwrap(), "channel:acme/c012");
        assert_eq!(name("acme", ""), None);
    }

    #[tokio::test]
    async fn setting_a_rule() {
        let app = setup(Value::Null);
        let set = async |who: Caller, resource: &str, visibility: Value| {
            let args = json!({"resource": resource, "visibility": visibility});
            call(&app, &who, "visibility_set", args).await.map(|o| o.structured)
        };
        let senders = json!(["github:1234", " github:1234", "workspace:acme"]);
        assert_eq!(
            set(owner(), "Target:One", senders).await.unwrap(),
            json!({"resource": "target:one", "visibility": ["github:1234", "workspace:acme"]})
        );
        assert_eq!(overrides(&app).unwrap(), [("target:one".into(), json!(["github:1234", "workspace:acme"]))]);
        assert_eq!(set(owner(), "target:nope", json!("shared")).await.unwrap_err().code, "not_found");
        put(&app, "target:nope", Some("private".into())).unwrap();
        assert!(set(owner(), "target:nope", json!("shared")).await.is_ok());
        assert!(set(owner(), "tool:send", json!("shared")).await.is_err());
        assert!(set(owner(), "target:one", json!("everyone")).await.is_err());
        assert_eq!(set(agent("claude"), "target:one", json!("shared")).await.unwrap_err().code, "forbidden");
    }

    #[test]
    fn target_names_start_with_the_typed_slug() {
        let mut target = row("captain", "c1", "One", &["one", "uno"]);
        target.address = "alpha:captain:C1".into();
        assert_eq!(target_names(&target, Some("Uno")), ["target:uno", "target:one"]);
        target.slugs.clear();
        assert_eq!(target_names(&target, Some("uno")), ["target:alpha:captain:c1"]);
    }
}
