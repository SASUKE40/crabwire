//! The audit log for the console. Rows of refused sign-ins and stored texts are cut down to what is safe to show.

use super::kit::{Answer, Failure, Params};
use crate::{
    Result,
    app::SharedApp,
    core::{agents, audit, chat::reason, conversations, projects, targets},
    http::login::Owner,
};
use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, net::IpAddr};

const MAX_NAMES: usize = 50;
const MAX_NAME: usize = 100;
const MAX_QUERY: usize = 200;
const MAX_WORDS: usize = 10;
const MAX_NAMED: usize = 1000;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/api/audit", get(list))
}

async fn list(State(app): State<SharedApp>, _owner: Owner, q: Params) -> Answer {
    let limit = q.int("limit", 1..=200)?.unwrap_or(50);
    let conversation = match q.text("conversation") {
        Some(handle) if !conversations::valid_handle(handle) => {
            return Err(Failure::new(400, "conversation must be a handle such as h_0123456789abcdef"));
        }
        handle => handle.map(str::to_string),
    };
    let filter = audit::Filter {
        action: actions(&q)?,
        origin: q.short("origin", MAX_NAME)?.map(str::to_string),
        outcome: q.short("outcome", MAX_NAME)?.map(str::to_string),
        before_id: q.int("cursor", 1..=i64::MAX)?,
        limit: limit as u32 + 1,
        also: search(&q)?,
        conversation,
        ..Default::default()
    };
    let mut rows = audit::list(&app, &filter)?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = rows.last().filter(|_| more).map(|r| r["id"].clone());
    let names = Names::load(&app).await;
    let items = rows.iter().map(|row| item(&app, &names, row)).collect::<Result<Vec<_>>>()?;
    Ok(Json(json!({"items": items, "next_cursor": next})))
}

/// `action` and `actions` together, as the filter takes them.
fn actions(q: &Params) -> Result<Option<String>, Failure> {
    let lists = ["action", "actions"].into_iter().filter_map(|name| q.0.find(name));
    let names: Vec<&str> = lists.flat_map(|l| l.split(',')).map(str::trim).filter(|n| !n.is_empty()).collect();
    if names.len() > MAX_NAMES || names.iter().any(|n| n.chars().count() > MAX_NAME || n.contains('\0')) {
        return Err(Failure::param("actions"));
    }
    Ok((!names.is_empty()).then(|| names.join(",")))
}

/// What the console shows of a row, for a search: a match in a text that is hidden there would tell what it says.
/// The marks are for `UNKNOWN_CALLER`, `SIGN_IN_PATHS` and `SAFE_DETAILS`.
fn shown() -> (String, Vec<String>) {
    let marks = |n: usize| vec!["?"; n].join(",");
    let sql = format!(
        "lower(replace(origin||' '||source||' '||action||' '
            ||CASE outcome WHEN 'ok' THEN '' WHEN 'error' THEN 'failed' ELSE outcome END||' '
            ||CASE WHEN target='' THEN destination WHEN action NOT IN ({}) OR target IN ({}) THEN target ELSE '' END||' '
            ||CASE WHEN detail IN ({}) OR action IN ('route_set','route_remove','auto_route') THEN detail ELSE '' END||' '
            ||coalesce((SELECT project FROM conversations WHERE handle=audit.conversation),''),'_',' '))",
        marks(UNKNOWN_CALLER.len()),
        marks(SIGN_IN_PATHS.len()),
        marks(SAFE_DETAILS.len()),
    );
    let values = UNKNOWN_CALLER.iter().chain(SIGN_IN_PATHS).chain(SAFE_DETAILS);
    (sql, values.map(|v| v.to_string()).collect())
}

/// Every word of `q` has to be in what is shown of a row. The console words the actions itself: the group of `named` at
/// the place of a word lists the actions it has that word for. Groups are parted by `;`, actions by `,`.
fn search(q: &Params) -> Result<Option<(String, Vec<String>)>, Failure> {
    let words: Vec<&str> = q.short("q", MAX_QUERY)?.unwrap_or_default().split_whitespace().collect();
    if words.len() > MAX_WORDS {
        return Err(Failure::param("q"));
    }
    let mut groups = q.text("named").unwrap_or_default().split(';');
    let (text, values) = shown();
    let (mut parts, mut args) = (vec![], vec![]);
    for word in &words {
        let named: Vec<&str> = groups.next().unwrap_or_default().split(',').filter(|n| !n.is_empty()).collect();
        if named.len() > MAX_NAMED || named.iter().any(|n| n.len() > MAX_NAME || n.contains('\0')) {
            return Err(Failure::param("named"));
        }
        parts.push(format!("(instr({text}, lower(?)) > 0 OR action IN ({}))", vec!["?"; named.len()].join(",")));
        args.extend(values.iter().cloned());
        args.push(word.replace('_', " "));
        args.extend(named.into_iter().map(String::from));
    }
    Ok((!words.is_empty()).then(|| (parts.join(" AND "), args)))
}

/// Display names by address.
struct Names(HashMap<String, String>);

impl Names {
    async fn load(app: &SharedApp) -> Self {
        let rows = targets::all(app, false).await.map(|(rows, _)| rows).unwrap_or_else(|e| {
            tracing::warn!("audit log without target names: {e}");
            vec![]
        });
        Self(rows.into_iter().map(|t| (t.address, t.name)).collect())
    }
}

/// Refusals before anyone was known: whatever was sent may be in the row.
const UNKNOWN_CALLER: [&str; 4] = ["auth_failure", "auth_missing", "oauth_refused", "rate_limited"];
const SIGN_IN_PATHS: &[&str] = &[
    "/api",
    "/auth/link",
    "/auth/logout",
    "/auth/oidc/callback",
    "/auth/oidc/start",
    "/auth/passkey/login/options",
    "/auth/passkey/login/verify",
    "/auth/passkey/register/options",
    "/auth/passkey/register/verify",
    "/auth/passkeys",
    "/auth/session",
    "/auth/setup",
    "/authorize",
    "/connect",
    "/connect/register",
    "/healthz",
    "/inbox/events",
    "/inbox/poll",
    "/login",
    "/mcp",
    "/pairing/code",
    "/pairing/companion",
    "/register",
    "/revoke",
    "/token",
];

/// Texts that say why, and that this server wrote itself without anything a caller sent.
const SAFE_DETAILS: &[&str] = &[
    "access_assertion_rejected",
    "already disconnected",
    "approved",
    "body too large",
    "check_failed",
    "conflict",
    "csrf",
    "delivery queue full",
    "delivery storage unavailable",
    "denied",
    "disabled",
    "expired",
    "failed",
    "forbidden",
    "identity_not_saved",
    "inbox-only key",
    "internal",
    "internal error",
    "invalid body",
    "invalid request id",
    "invalid_grant",
    "invalid_request",
    "major",
    "missing_permission",
    "no credential",
    "not pending",
    "not_found",
    "rate_limited",
    "request id already used",
    "revoked",
    "revoked webhook",
    "rolled_back",
    "secret",
    "secret not set",
    "secret unusable",
    "setup_failed",
    "unavailable",
    "unknown webhook",
    "updated",
    "upstream_error",
    "url",
    "used",
    // Modes and visibility.
    "assist",
    "inherit",
    "off",
    "triage",
    "watch",
    "work",
    "\"private\"",
    "\"shared\"",
    reason::ASSIST_TARGET,
    reason::BOT,
    reason::CAPTAIN,
    reason::CHANNEL,
    reason::FAILED,
    reason::OFF,
    reason::OTHER_PROJECT,
    reason::OWNER_ONLY,
    reason::PAUSED,
    reason::PROJECT_UNAVAILABLE,
    reason::RATE,
    reason::ROUTE_CHANGED,
    reason::TARGET,
    reason::TARGET_UNAVAILABLE,
    reason::TRIAGE_AGENT,
    reason::WORK_TARGET,
];

fn item(app: &SharedApp, names: &Names, row: &Value) -> Result<Value> {
    let text = |key: &str| row[key].as_str().unwrap_or_default();
    let stranger = UNKNOWN_CALLER.contains(&text("action"));
    let known_ip = text("client").parse::<IpAddr>().is_ok();
    let conversation = row["conversation"].as_str().map(|h| conversations::get(app, h)).transpose()?.flatten();
    let extra = if stranger { Extra::default() } else { Extra::of(app, names, row)? };
    let project = conversation.and_then(|c| c.project).or(extra.project);
    Ok(json!({
        "id": row["id"], "at": row["at"], "origin": row["origin"], "source": row["source"],
        "client": (!stranger || known_ip).then(|| text("client")),
        "destination": row["destination"], "action": row["action"], "outcome": row["outcome"],
        "target": (!stranger || SIGN_IN_PATHS.contains(&text("target"))).then(|| text("target")),
        "ref": (!stranger).then(|| text("ref")),
        "project": project, "metadata": extra.shown,
        "detail": SAFE_DETAILS.iter().find(|safe| **safe == text("detail")),
        "excerpt": text("excerpt").is_empty().then_some(""),
    }))
}

/// What can be worked out from a row for display.
#[derive(Default)]
struct Extra {
    project: Option<String>,
    shown: Map<String, Value>,
}

impl Extra {
    fn of(app: &SharedApp, names: &Names, row: &Value) -> Result<Self> {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let (action, target, detail) = (text("action"), text("target"), text("detail"));
        let mut out = Self::default();
        if let Some(agent) = target.strip_prefix("agent:") {
            out.put("agent", agent);
            out.put("target_label", agents::label(app, agent));
        } else if let Some(slug) = target.strip_prefix("project:") {
            out.project = Some(slug.to_string());
            if let Some(name) = projects::get(app, slug)?.as_ref().and_then(|p| p["name"].as_str()) {
                out.put("target_label", name);
            }
        } else if let Some(name) = names.0.get(target) {
            out.put("target_name", name.as_str());
            out.put("target_label", name.as_str());
        }
        match action {
            "route_set" | "route_remove" | "auto_route" => out.route(detail),
            _ if action.starts_with("memory_") => out.memory(action, target, detail),
            "turn_cap" => {
                let cap = detail.split_whitespace().find_map(|w| w.parse::<u64>().ok());
                cap.map(|cap| out.shown.insert("turn_cap".into(), cap.into()));
            }
            _ => {}
        }
        Ok(out)
    }

    fn put(&mut self, key: &str, value: impl Into<Value>) {
        self.shown.insert(key.into(), value.into());
    }

    /// `agent <name or any>, project <slug or any>`
    fn route(&mut self, detail: &str) {
        let parts = detail.strip_prefix("agent ").and_then(|d| d.split_once(", project "));
        let Some((agent, project)) = parts else { return };
        if agent != "any" {
            self.put("agent", agent);
        }
        self.project = Some(project.to_string()).filter(|p| p != "any");
    }

    /// The path tells the scope; a move also stored where the entry came from.
    fn memory(&mut self, action: &str, path: &str, detail: &str) {
        let mut parts = path.trim_start_matches("/memories/").split('/');
        let scope = match (parts.next(), parts.next()) {
            (Some("general"), _) => "general".to_string(),
            (Some("projects"), Some(slug)) => format!("project:{slug}"),
            (Some("agents"), Some(name)) => format!("agent:{name}"),
            _ => return,
        };
        self.project = scope.strip_prefix("project:").map(str::to_string);
        if matches!(action, "memory_move" | "memory_promote") {
            if let Some(from) = detail.strip_prefix("from ") {
                self.put("from_scope", from);
            }
            self.put("to_scope", scope);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::testing::{Console, error},
        *,
    };
    use crate::{app::App, config::test_config, types::Caller};

    fn write(app: &SharedApp, action: &str, target: &str, outcome: &str, detail: &str) {
        let entry = audit::Entry::by(&Caller::system("test"), "crabwire", action);
        audit::record(app, entry.target(target).outcome(outcome, detail));
    }

    #[tokio::test]
    async fn parameters_and_pages() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        app.store.with(|c| Ok(c.execute("DELETE FROM audit", [])?)).unwrap();
        for action in ["send", "agent_send", "route_set", "wake"] {
            write(&app, action, "", "ok", "");
        }
        let (status, page) = console.get("/audit?limit=3").await;
        let actions = |page: &Value| -> Vec<String> {
            page["items"].as_array().unwrap().iter().map(|i| i["action"].as_str().unwrap().into()).collect()
        };
        assert_eq!((status, actions(&page)), (200, vec!["wake".into(), "route_set".into(), "agent_send".into()]));
        let next = page["next_cursor"].as_i64().unwrap();
        let (_, last) = console.get(&format!("/audit?limit=3&cursor={next}")).await;
        assert_eq!((actions(&last), &last["next_cursor"]), (vec!["send".into()], &Value::Null));
        let (_, both) = console.get("/audit?action=send&actions=wake,,").await;
        assert_eq!(actions(&both), ["wake", "agent_send", "send"]);
        assert_eq!(actions(&console.get("/audit?outcome=failed").await.1), [""; 0]);

        for (query, code) in [
            ("limit=0", "invalid limit"),
            ("limit=201", "invalid limit"),
            ("limit=%2B5", "invalid limit"),
            ("limit=12345678901234567890", "invalid limit"),
            ("limit=", "invalid limit"),
            ("cursor=0", "invalid cursor"),
            ("cursor=1.5", "invalid cursor"),
        ] {
            assert_eq!(console.get(&format!("/audit?{query}")).await, (400, error(code)), "{query}");
        }
        let many = vec!["a"; 51].join(",");
        assert_eq!(console.get(&format!("/audit?actions={many}")).await, (400, error("invalid actions")));
        let long = "a".repeat(101);
        assert_eq!(console.get(&format!("/audit?action={long}")).await, (400, error("invalid actions")));
        let (status, body) = console.get("/audit?conversation=web").await;
        assert!(status == 400 && body["error"].as_str().unwrap().contains(' '));
    }

    #[tokio::test]
    async fn refused_sign_ins_show_nothing_that_was_sent() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        for (path, client) in [("/hidden/hunter2", "somebody"), ("/mcp", "203.0.113.9")] {
            let mut entry = audit::Entry::by(&Caller::system("http"), "crabwire", "auth_failure").target(path);
            (entry.client, entry.ref_) = (client.into(), "hunter2".into());
            entry.excerpt = "hunter2".into();
            audit::record(&app, entry.outcome("refused", "token hunter2 was wrong"));
        }
        let (_, body) = console.get("/audit?action=auth_failure").await;
        assert!(!body.to_string().contains("hunter2"), "{body}");
        let [known, unknown] = [&body["items"][0], &body["items"][1]];
        assert_eq!((&known["target"], &known["client"]), (&json!("/mcp"), &json!("203.0.113.9")));
        assert_eq!(
            (&unknown["target"], &unknown["client"], &unknown["ref"]),
            (&Value::Null, &Value::Null, &Value::Null)
        );
        assert_eq!((&known["detail"], &known["excerpt"], &known["metadata"]), (&Value::Null, &Value::Null, &json!({})));
    }

    #[tokio::test]
    async fn a_search_finds_what_is_shown_and_nothing_else() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        app.store.with(|c| Ok(c.execute("DELETE FROM audit", [])?)).unwrap();
        write(&app, "agent_send", "agent:muse", "ok", "a private hunter2");
        write(&app, "memory_write", "/memories/projects/porto/facts/mem_17.md", "ok", "");
        write(&app, "route_set", "agent:codex", "error", "agent any, project flat");
        write(&app, "auth_failure", "/hidden/hunter2", "refused", "no credential");
        let found = async |query: &str| -> Vec<String> {
            let (status, page) = console.get(&format!("/audit?{query}")).await;
            assert_eq!(status, 200, "{query}: {page}");
            page["items"].as_array().unwrap().iter().map(|i| i["action"].as_str().unwrap().into()).collect()
        };
        for (query, actions) in [
            ("q=MUSE", &["agent_send"][..]),
            ("q=porto", &["memory_write"]),
            ("q=mem_17", &["memory_write"]),
            ("q=%25", &[]),
            ("q=flat", &["route_set"]),
            ("q=failed", &["route_set"]),
            ("q=refused+credential", &["auth_failure"]),
            ("q=refused+porto", &[]),
            ("q=hunter2", &[]),
            ("q=hidden", &[]),
            ("q=ok", &[]),
            // "sign in" is what the console calls it.
            ("q=sign&named=auth_failure,login_link_used", &["auth_failure"]),
            ("q=note+porto&named=memory_write;", &["memory_write"]),
            ("q=porto+note&named=;memory_write", &["memory_write"]),
            ("q=muse+note&named=;memory_write", &[]),
            ("q=porto&actions=route_set", &[]),
            ("q=++&limit=1", &["auth_failure"]),
        ] {
            assert_eq!(found(query).await, actions, "{query}");
        }
        let long = "a".repeat(201);
        for (query, name) in [(format!("q={long}"), "q"), ("q=a+b+c+d+e+f+g+h+i+j+k".into(), "q")] {
            assert_eq!(console.get(&format!("/audit?{query}")).await, (400, error(&format!("invalid {name}"))));
        }
        let many = vec!["a"; 1001].join(",");
        assert_eq!(console.get(&format!("/audit?q=a&named={many}")).await, (400, error("invalid named")));
    }

    #[tokio::test]
    async fn rows_carry_what_the_console_shows() {
        let app = App::for_tests(test_config(json!({})));
        write(&app, "memory_move", "/memories/projects/web/notes/a.md", "ok", "from agent:codex");
        write(&app, "route_set", "agent:codex", "ok", "agent any, project web");
        write(&app, "turn_cap", "", "refused", "paused after 200 turns");
        write(&app, "chat_event", "", "dropped", reason::OFF);
        let (_, body) = Console::new(&app).await.get("/audit?actions=memory_move,route_set,turn_cap,chat_event").await;
        let [event, cap, route, moved] = [0, 1, 2, 3].map(|n| &body["items"][n]);
        assert_eq!((&event["detail"], &event["excerpt"]), (&json!(reason::OFF), &json!("")));
        assert_eq!((&cap["metadata"], &cap["detail"]), (&json!({"turn_cap": 200}), &Value::Null));
        assert_eq!(route["metadata"], json!({"agent": "codex", "target_label": "Codex"}));
        assert_eq!(route["project"], "web");
        assert_eq!(moved["metadata"], json!({"from_scope": "agent:codex", "to_scope": "project:web"}));
        assert_eq!(moved["project"], "web");
        let keys = [
            "id",
            "at",
            "origin",
            "source",
            "client",
            "destination",
            "action",
            "outcome",
            "target",
            "ref",
            "project",
            "metadata",
            "detail",
            "excerpt",
        ];
        assert!(keys.iter().all(|k| moved.get(k).is_some()));
    }
}
