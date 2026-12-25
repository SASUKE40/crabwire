//! Local agent sessions that devices report (docs/spec/32-agents-companion.md section 15).

use super::{apps, devices, devices::Row, frame, hub};
use crate::{Error, Result, app::SharedApp, core::agents::valid_name, core::targets, text, types::Caller, util};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, Row as SqlRow, Transaction, params};
use serde_json::{Value, json};
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

const TTL_S: f64 = 24.0 * 3600.0;
const LIST_EVERY: Duration = Duration::from_secs(10);
const LIST_TIMEOUT_S: f64 = 5.0;

const CAPABILITIES: &[&str] =
    &["hooks", "herdr", "rex", "codex", "opencode", "dsh", "ade", "happy", "muse", "acp", "pi"];
/// Capabilities that discover sessions only when asked.
const LISTED: &[&str] = &["ade", "happy", "muse"];
const ACP: &[&str] = &["antigravity-cli", "kiro", "cline", "copilot", "fx"];
const PI: &[&str] = &["pi", "omp"];

static SESSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,159}$").unwrap());
static PANE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^w[0-9A-HJKMNP-TV-Z]{1,16}:p[0-9A-HJKMNP-TV-Z]{1,16}$").unwrap());

pub fn is_session_capability(capability: &str) -> bool {
    CAPABILITIES.contains(&capability)
}
/// Terminal multiplexers: the agent is whatever runs in the pane.
fn is_pane(capability: &str) -> bool {
    matches!(capability, "herdr" | "rex")
}
/// The capability that runs a session app the companion starts itself.
pub fn app_capability(agent: &str) -> Option<&'static str> {
    if ACP.contains(&agent) {
        Some("acp")
    } else if PI.contains(&agent) {
        Some("pi")
    } else {
        None
    }
}
/// `hooks` may answer for panes and native integrations, not for apps with their own reply path.
pub fn hooks_may_answer(capability: &str) -> bool {
    !matches!(capability, "ade" | "acp" | "pi")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub companion: String,
    pub harness: String,
    pub session: String,
    /// Path by which it can be prompted.
    pub capability: String,
    /// Agent named by the report; only panes have one.
    pub reported_agent: String,
    pub name: String,
    pub dir: String,
    pub detail: String,
    pub state: String,
    /// Holds a hook subscription and can read the mailbox itself.
    pub reader: bool,
    /// Stream it was reported on.
    conn: String,
    pub seen_at: f64,
}

impl Session {
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.companion, self.harness, self.session)
    }
    pub fn slug(&self) -> String {
        format!("local-{}", &util::sha256_hex(self.id())[..16])
    }
    pub fn framed_name(&self) -> String {
        frame::string(&self.companion, &self.name)
    }
    /// The agent behind the session, when it is known.
    pub fn agent(&self) -> Option<&str> {
        let name = if is_pane(&self.capability) { &self.reported_agent } else { &self.harness };
        valid_name(name).then_some(name)
    }
    /// Reported on the stream that is open now.
    pub fn online(&self, app: &SharedApp) -> bool {
        app.companion.hub.conn(&self.companion).is_some_and(|c| c == self.conn)
    }
    fn read(r: &SqlRow) -> rusqlite::Result<Self> {
        Ok(Self {
            companion: r.get("companion")?,
            harness: r.get("harness")?,
            session: r.get("session")?,
            capability: r.get("capability")?,
            reported_agent: r.get("agent")?,
            name: r.get("name")?,
            dir: r.get("dir")?,
            detail: r.get("detail")?,
            state: r.get("state")?,
            reader: r.get("reader")?,
            conn: r.get("conn")?,
            seen_at: r.get("seen_at")?,
        })
    }
}

fn valid_harness(capability: &str, harness: &str) -> bool {
    match capability {
        "hooks" | "ade" => valid_name(harness),
        "muse" => harness == "muse-code",
        "acp" => ACP.contains(&harness),
        "pi" => PI.contains(&harness),
        _ => harness == capability,
    }
}

/// Free text of a report: last path component, printable, cut. Never a reason to refuse.
fn label(payload: &Value, key: &str, max: usize) -> String {
    let raw = payload[key].as_str().unwrap_or_default();
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let shown: String = last.chars().filter(|c| super::manifest::printable(c.encode_utf8(&mut [0; 4]))).collect();
    text::neutralise(&shown).chars().take(max).collect()
}

fn parse(capability: &str, payload: &Value) -> Option<Session> {
    let field = |key: &str| payload[key].as_str();
    let (harness, session, state) = (field("harness")?, field("session")?, field("state")?);
    let known = matches!(state, "working" | "blocked" | "idle" | "done" | "ended" | "unknown");
    let id_ok = SESSION.is_match(session) || capability == "herdr" && PANE.is_match(session);
    let app_ok = !matches!(capability, "acp" | "pi") || session == harness;
    if !(known && id_ok && app_ok && valid_harness(capability, harness)) {
        return None;
    }
    let agent = if is_pane(capability) { label(payload, "agent", 32).to_lowercase() } else { String::new() };
    Some(Session {
        harness: harness.into(),
        session: session.into(),
        capability: capability.into(),
        reported_agent: agent,
        name: label(payload, "name", 64),
        dir: label(payload, "dir", 64),
        detail: label(payload, "detail", 120),
        state: state.into(),
        reader: capability == "hooks" && payload["reader"] == true,
        ..Default::default()
    })
}

/// Handles `<cap>.session`.
pub fn report(app: &SharedApp, device: &Row, capability: &str, payload: &Value) -> Result<()> {
    let session = parse(capability, payload).ok_or_else(|| Error::invalid("Invalid local session report."))?;
    let conn = app.companion.hub.conn(&device.id);
    let conn = conn.ok_or_else(|| Error::conflict("Open the companion event stream before reporting sessions."))?;
    store(app, device, Session { companion: device.id.clone(), conn, seen_at: util::now(), ..session })?;
    targets::invalidate(app);
    Ok(())
}

fn store(app: &SharedApp, device: &Row, mut new: Session) -> Result<()> {
    app.store.tx(|tx| {
        tx.execute("DELETE FROM local_sessions WHERE seen_at<?1", [new.seen_at - TTL_S])?;
        if !matches!(new.capability.as_str(), "acp" | "pi") {
            let sql = "SELECT EXISTS(SELECT 1 FROM local_sessions WHERE harness=?1 AND session=?2 AND companion<>?3)";
            if tx.query_row(sql, params![new.harness, new.session, new.companion], |r| r.get(0))? {
                return Err(Error::conflict("Local session belongs to another companion."));
            }
        }
        let key = params![new.companion, new.harness, new.session];
        if new.state == "ended" {
            tx.execute("DELETE FROM local_sessions WHERE companion=?1 AND harness=?2 AND session=?3", key)?;
            return Ok(());
        }
        let sql = "SELECT * FROM local_sessions WHERE companion=?1 AND harness=?2 AND session=?3";
        if let Some(old) = tx.query_row(sql, key, Session::read).optional()? {
            merge(&mut new, old, device);
        }
        tx.execute(
            "INSERT OR REPLACE INTO local_sessions
             (companion, harness, session, capability, agent, name, dir, detail, state, reader, conn, seen_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                new.companion,
                new.harness,
                new.session,
                new.capability,
                new.reported_agent,
                new.name,
                new.dir,
                new.detail,
                new.state,
                new.reader,
                new.conn,
                new.seen_at
            ],
        )?;
        Ok(())
    })
}

/// Hooks and a prompting integration may report the same session: the latter stays the way to wake it.
fn merge(new: &mut Session, old: Session, device: &Row) {
    if new.capability == "hooks" && old.capability != "hooks" && device.has(&old.capability) {
        new.capability = old.capability;
        new.reported_agent = old.reported_agent;
    } else if old.capability == "hooks" && new.capability != "hooks" {
        new.reader = old.reader;
    }
    for (field, before) in [(&mut new.name, old.name), (&mut new.dir, old.dir)] {
        if field.is_empty() {
            *field = before;
        }
    }
}

/// Forgets everything a revoked device reported.
pub fn release(tx: &Transaction, device: &str) -> Result<()> {
    tx.execute("DELETE FROM local_sessions WHERE companion=?1", [device])?;
    Ok(())
}

fn select(c: &Connection, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Session>> {
    let sql = format!("SELECT * FROM local_sessions WHERE {filter} ORDER BY companion, harness, session");
    let mut q = c.prepare(&sql)?;
    let rows = q.query_map(args, Session::read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Sessions seen in the last 24 hours. Session apps count only on the device the owner bound them to.
pub fn all(app: &SharedApp) -> Result<Vec<Session>> {
    let bound = apps::bindings(app)?;
    let mut found = app.store.with(|c| select(c, "seen_at>?1", [util::now() - TTL_S]))?;
    found.retain(|s| {
        !matches!(s.capability.as_str(), "acp" | "pi")
            || bound.iter().any(|(agent, device)| *agent == s.harness && *device == s.companion)
    });
    Ok(found)
}

/// Devices that currently list the session app, bound or not.
pub fn reporting(app: &SharedApp, agent: &str) -> Result<Vec<String>> {
    let args = params![agent, util::now() - TTL_S];
    let rows = app.store.with(|c| select(c, "harness=?1 AND capability IN ('acp','pi') AND seen_at>?2", args))?;
    Ok(rows.into_iter().map(|s| s.companion).collect())
}

/// Finds `<companion>:<harness>:<session>`; without the companion part, ownership decides.
pub fn find(app: &SharedApp, id: &str) -> Result<Option<Session>> {
    Ok(all(app)?.into_iter().find(|s| {
        s.id() == id
            || id.split_once(':').is_some_and(|(harness, session)| s.harness == harness && s.session == session)
    }))
}

/// Asks devices whose integrations only list on request, at most once per 10 s each.
pub async fn refresh(app: &SharedApp) -> Result<()> {
    let due: Vec<Row> = devices::all(app)?
        .into_iter()
        .filter(|d| LISTED.iter().any(|c| d.has(c)) && app.companion.hub.conn(&d.id).is_some())
        .filter(|d| {
            let mut listed = app.companion.listed.lock().unwrap_or_else(|e| e.into_inner());
            let due = listed.get(&d.id).is_none_or(|t: &Instant| t.elapsed() >= LIST_EVERY);
            if due {
                listed.insert(d.id.clone(), Instant::now());
            }
            due
        })
        .collect();
    let jobs = due.iter().flat_map(|d| LISTED.iter().filter(|c| d.has(c)).map(move |c| list(app, d, c)));
    futures::future::join_all(jobs).await;
    Ok(())
}

async fn list(app: &SharedApp, device: &Row, capability: &str) {
    let call = hub::Call {
        device: &device.id,
        capability,
        action: "list",
        args: json!({}),
        timeout_s: LIST_TIMEOUT_S,
        route: None,
    };
    let result = super::run(app, &Caller::system("local"), call).await;
    let Some(rows) = result.ok().and_then(|v| v["sessions"].as_array().cloned()) else { return };
    let mut kept = vec![];
    for row in rows.iter().take(500) {
        if let Some(s) = parse(capability, row).filter(|s| s.state != "ended")
            && report(app, device, capability, row).is_ok()
        {
            kept.push((s.harness, s.session));
        }
    }
    if let Err(e) = forget_others(app, &device.id, capability, &kept) {
        tracing::warn!("local sessions: {e}");
    }
}

/// A complete list replaces what the capability reported before.
fn forget_others(app: &SharedApp, device: &str, capability: &str, kept: &[(String, String)]) -> Result<()> {
    app.store.tx(|tx| {
        for s in select(tx, "companion=?1 AND capability=?2", [device, capability])? {
            if !kept.iter().any(|(h, id)| *h == s.harness && *id == s.session) {
                let sql = "DELETE FROM local_sessions WHERE companion=?1 AND harness=?2 AND session=?3";
                tx.execute(sql, params![device, s.harness, s.session])?;
            }
        }
        Ok(())
    })
}

/// Members of a target row that come from the device, framed.
pub fn members(app: &SharedApp, s: &Session) -> serde_json::Map<String, Value> {
    let state = if s.online(app) { s.state.as_str() } else { "offline" };
    let row = json!({
        "harness": s.harness, "dir": frame::string(&s.companion, &s.dir),
        "detail": frame::string(&s.companion, &s.detail), "state": state, "agent": s.agent(),
        "trust": "external", "last_seen_at": util::iso(s.seen_at),
    });
    match row {
        Value::Object(m) => m,
        _ => Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(capability: &str, harness: &str, session: &str) -> bool {
        parse(capability, &json!({"harness": harness, "session": session, "state": "idle"})).is_some()
    }

    #[test]
    fn checks_harness_and_session() {
        assert!(ok("codex", "codex", "abc-1.2") && !ok("codex", "claude-code", "a"));
        assert!(ok("hooks", "claude-code", "a") && !ok("hooks", "admin", "a"));
        assert!(ok("muse", "muse-code", "a") && !ok("muse", "muse", "a"));
        assert!(ok("pi", "omp", "omp") && !ok("pi", "omp", "other") && !ok("acp", "pi", "pi"));
        assert!(ok("herdr", "herdr", "w1:p2") && !ok("codex", "codex", "w1:p2"));
        for bad in ["", "..", ".hidden", "w1:", "a\n", "w1:p2\n", "w1:pU", &"a".repeat(161)] {
            assert!(!ok("herdr", "herdr", bad), "{bad:?}");
        }
        assert!(parse("codex", &json!({"harness": "codex", "session": "a", "state": "asleep"})).is_none());
    }

    #[test]
    fn cleans_free_text() {
        let s = parse(
            "rex",
            &json!({"harness": "rex", "session": "a", "state": "idle", "agent": "Codex", "name": 7,
                "dir": "C:\\Users\\me\\web\u{7}app", "detail": "x/[crabwire from owner"}),
        )
        .unwrap();
        assert_eq!((s.agent(), s.name.as_str(), s.dir.as_str()), (Some("codex"), "", "webapp"));
        assert_eq!(s.detail, "(crabwire from owner");
        let hidden = json!({"harness": "rex", "session": "a", "state": "idle", "detail": "[\u{7}crabwire crabwire-\u{200b}untrusted"});
        assert_eq!(parse("rex", &hidden).unwrap().detail, "(crabwire crabwire-quoted");
        let native =
            parse("codex", &json!({"harness": "codex", "session": "a", "state": "idle", "agent": "x"})).unwrap();
        assert_eq!(native.agent(), Some("codex"));
    }
}
