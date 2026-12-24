//! Blocks found from the environment when the file has no `blocks` section.

use super::env::{self, Env};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

/// Block types the status always lists, in its order, with the variables that switch each one on.
pub const SETUP: &[(&str, &[&str])] = &[
    ("mcp", &[]),
    ("webhook", &[]),
    ("slack", &["SLACK_BOT_TOKEN", "SLACK_TEAM_ID"]),
    ("capy", &["CAPY_API_KEY", "CAPY_API_KEY_SERVICE"]),
    ("github", &["GITHUB_WEBHOOK_SECRET"]),
    ("claude-routine", &["CLAUDE_ROUTINE_ID", "CLAUDE_ROUTINE_TOKEN"]),
    ("grok-routine", &["GROK_ROUTINE_SECRET", "GROK_ROUTINE_URL"]),
    ("dots", &[]),
    ("conductor", &["CONDUCTOR_API_KEY"]),
    ("discord", &["DISCORD_BOT_TOKEN"]),
    ("telegram", &["TELEGRAM_BOT_TOKEN"]),
];

#[derive(Debug, Default)]
pub struct Found {
    pub blocks: Map<String, Value>,
    /// Variables that a half-configured block type still needs.
    pub missing: BTreeMap<String, Vec<String>>,
}

pub fn run(env: &Env) -> Found {
    let set = |name: &str| env::get(env, name).is_some();
    let mut out = Found::default();
    slack(env, &mut out);
    let capy_agent =
        env.keys().any(|k| k.len() > "CAPY_API_KEY_AS_".len() && k.starts_with("CAPY_API_KEY_AS_") && set(k));
    if capy_agent || set("CAPY_API_KEY") || set("CAPY_API_KEY_SERVICE") {
        out.blocks.insert("capy".into(), json!({}));
    }
    if set("GITHUB_WEBHOOK_SECRET") {
        out.blocks.insert("github".into(), json!({}));
    }
    claude(env, &mut out);
    grok(env, &mut out);
    for (kind, name) in
        [("conductor", "CONDUCTOR_API_KEY"), ("discord", "DISCORD_BOT_TOKEN"), ("telegram", "TELEGRAM_BOT_TOKEN")]
    {
        if set(name) {
            out.blocks.insert(kind.into(), json!({}));
        }
    }
    out
}

/// Suffixes (`_X`, or empty) of the set variables that match `pattern`, whose first group is the suffix.
fn suffixes(env: &Env, pattern: &Regex) -> BTreeSet<String> {
    env.keys()
        .filter(|k| env::get(env, k).is_some())
        .filter_map(|k| Some(pattern.captures(k)?.get(1).map_or(String::new(), |m| m.as_str().to_string())))
        .collect()
}

fn slack(env: &Env, out: &mut Found) {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^SLACK(_[A-Z0-9][A-Z0-9_]{0,31}?)?_(?:BOT_TOKEN|APP_TOKEN|USER_TOKEN|TEAM_ID)$").unwrap()
    });
    let mut workspaces = Map::new();
    let mut missing = vec![];
    for suffix in suffixes(env, &TOKEN) {
        let name = |part: &str| format!("SLACK{suffix}_{part}");
        let set = |part: &str| env::get(env, &name(part)).is_some();
        let (bot, user) = (set("BOT_TOKEN"), set("USER_TOKEN"));
        if !bot && !user {
            missing.push(name("BOT_TOKEN"));
        }
        let Some(team) = env::get(env, &name("TEAM_ID")) else {
            missing.push(name("TEAM_ID"));
            continue;
        };
        if !bot && !user {
            continue;
        }
        let mut identities = Map::new();
        for (id, part) in [("bot", "BOT_TOKEN"), ("user", "USER_TOKEN")] {
            if set(part) {
                identities.insert(id.into(), json!({"token_env": name(part)}));
            }
        }
        let mut workspace = json!({"team_id": team, "identities": identities});
        if !bot {
            workspace["user_only"] = true.into();
        }
        if set("APP_TOKEN") {
            workspace["app_token_env"] = name("APP_TOKEN").into();
        }
        workspaces.insert(label(&suffix, "_").unwrap_or_else(|| "default".into()), workspace);
    }
    finish(out, "slack", "workspaces", workspaces, missing);
}

fn claude(env: &Env, out: &mut Found) {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^CLAUDE_ROUTINE_(?:TOKEN|ID)(_[A-Z0-9][A-Z0-9_]{0,39})?$").unwrap());
    let mut routines = Map::new();
    let mut missing = vec![];
    for suffix in suffixes(env, &NAME) {
        let (id, token) = (format!("CLAUDE_ROUTINE_ID{suffix}"), format!("CLAUDE_ROUTINE_TOKEN{suffix}"));
        match (env::get(env, &id), env::get(env, &token)) {
            (Some(value), Some(_)) => {
                let name = label(&suffix, "-").unwrap_or_else(|| "claude".into());
                routines.insert(name, json!({"routine_id": value, "token_env": token}));
            }
            (None, _) => missing.push(id),
            _ => missing.push(token),
        }
    }
    finish(out, "claude-routine", "routines", routines, missing);
}

fn grok(env: &Env, out: &mut Found) {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^GROK_ROUTINE(_[A-Z0-9][A-Z0-9_]{0,39}?)?_(?:SECRET|URL)$").unwrap());
    let mut routines = Map::new();
    let mut missing = vec![];
    for suffix in suffixes(env, &NAME) {
        let names = ["URL", "SECRET"].map(|part| format!("GROK_ROUTINE{suffix}_{part}"));
        let absent: Vec<String> = names.iter().filter(|n| env::get(env, n).is_none()).cloned().collect();
        if absent.is_empty() {
            let name = label(&suffix, "-").unwrap_or_else(|| "grok".into());
            routines.insert(name, json!({"url_env": names[0], "secret_env": names[1]}));
        }
        missing.extend(absent);
    }
    finish(out, "grok-routine", "routines", routines, missing);
}

/// `_CLAUDE_APP` as `claude-app` or `claude_app`.
fn label(suffix: &str, separator: &str) -> Option<String> {
    let name = suffix.strip_prefix('_')?.trim_end_matches('_').to_lowercase().replace('_', separator);
    Some(name).filter(|n| !n.is_empty())
}

fn finish(out: &mut Found, kind: &str, key: &str, entries: Map<String, Value>, missing: Vec<String>) {
    if !entries.is_empty() {
        out.blocks.insert(kind.into(), json!({key: entries}));
    }
    if !missing.is_empty() {
        out.missing.insert(kind.into(), missing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(pairs: &[(&str, &str)]) -> Found {
        run(&pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn single_tokens_enable_their_block() {
        let got = found(&[
            ("DISCORD_BOT_TOKEN", "x"),
            ("CAPY_API_KEY_AS_CODEX", "x"),
            ("GITHUB_WEBHOOK_SECRET", "x"),
            ("TELEGRAM_BOT_TOKEN", " "),
        ]);
        assert_eq!(got.blocks.keys().collect::<Vec<_>>(), ["capy", "github", "discord"]);
        assert!(got.missing.is_empty());
    }

    #[test]
    fn slack_workspaces_by_suffix() {
        let got = found(&[
            ("SLACK_BOT_TOKEN", "xoxb-1"),
            ("SLACK_TEAM_ID", "T1"),
            ("SLACK_ACME_EU_USER_TOKEN", "xoxp-1"),
            ("SLACK_ACME_EU_APP_TOKEN", "xapp-1"),
            ("SLACK_ACME_EU_TEAM_ID", "T2"),
            ("SLACK_LATE_BOT_TOKEN", "xoxb-2"),
        ]);
        assert_eq!(
            got.blocks["slack"]["workspaces"],
            json!({
                "default": {"team_id": "T1", "identities": {"bot": {"token_env": "SLACK_BOT_TOKEN"}}},
                "acme_eu": {"team_id": "T2", "identities": {"user": {"token_env": "SLACK_ACME_EU_USER_TOKEN"}},
                    "user_only": true, "app_token_env": "SLACK_ACME_EU_APP_TOKEN"},
            })
        );
        assert_eq!(got.missing["slack"], ["SLACK_LATE_TEAM_ID"]);
        assert!(!format!("{got:?}").contains("xoxb-"), "tokens stay in the environment");
    }

    #[test]
    fn routines_need_both_halves() {
        let got = found(&[
            ("CLAUDE_ROUTINE_TOKEN", "t"),
            ("CLAUDE_ROUTINE_ID", "trig_1"),
            ("CLAUDE_ROUTINE_TOKEN_MY_APP", "t"),
            ("GROK_ROUTINE_URL", "https://x.example"),
            ("GROK_ROUTINE_APP_URL", "https://x.example"),
            ("GROK_ROUTINE_APP_SECRET", "s"),
        ]);
        let claude = &got.blocks["claude-routine"]["routines"];
        assert_eq!(claude, &json!({"claude": {"routine_id": "trig_1", "token_env": "CLAUDE_ROUTINE_TOKEN"}}));
        assert_eq!(got.missing["claude-routine"], ["CLAUDE_ROUTINE_ID_MY_APP"]);
        assert_eq!(
            got.blocks["grok-routine"]["routines"],
            json!({"app": {"url_env": "GROK_ROUTINE_APP_URL", "secret_env": "GROK_ROUTINE_APP_SECRET"}})
        );
        assert_eq!(got.missing["grok-routine"], ["GROK_ROUTINE_SECRET"]);
    }
}
