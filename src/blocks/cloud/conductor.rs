//! Conductor: workspaces and sessions in Conductor's cloud. The work also lies in the mailbox `conductor`, so the
//! session can answer with crabwire's tools; for sessions crabwire started, the transcript is read as well.

use super::{
    SPEAKS, answer, base, give_up,
    http::{Fail, SMALL, call, id_of, valid_id},
    is_waiting,
    keys::{self, Key},
    routines,
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::{Block, Level, Manifest, Outgoing},
    companion_server::prompts,
    config::BlockCfg,
    core::messaging,
    text,
    types::*,
    util,
};
use futures::{StreamExt, stream};
use reqwest::Method;
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

const TITLE: &str = "Conductor";
const ENV: &str = "CONDUCTOR_API_KEY";
const AGENT: &str = "conductor";
const BASE: &str = "https://api.conductor.build/v0";
const LEVEL: &str = "L2";
const TIMEOUT: Duration = Duration::from_secs(10);
/// The core waits 10 s for a listing, so what is known by then has to be enough.
const DISCOVERY: Duration = Duration::from_secs(9);
const MAX_ANSWER: usize = 8 * SMALL;
const PAGE: usize = 100;
const MAX_PAGES: usize = 100;
const TICK: Duration = Duration::from_secs(5);
/// First and longest pause between two looks at a session, and when to stop looking.
const FIRST_S: f64 = 120.0;
const LONGEST_S: f64 = 1800.0;
const LIFE_S: f64 = 86_400.0;
const KEEP_S: f64 = 30.0 * LIFE_S;
const MODELS: [(&str, &str); 3] = [("codex", "gpt-6.2-sol"), ("claude", "opus-5-5-1m"), ("cursor", "composer-2.5")];

pub(super) struct Conductor {
    cfg: BlockCfg,
    /// Coding agent and model of new workspaces.
    agent: String,
    model: String,
    /// No request before this time, because Conductor asked for a pause.
    paused_until: Mutex<Option<Instant>>,
}

pub(super) fn make(cfg: BlockCfg) -> Result<Conductor> {
    let agent = cfg.str("agent").unwrap_or(MODELS[0].0).to_string();
    let usual = MODELS
        .iter()
        .find(|(name, _)| *name == agent)
        .ok_or_else(|| Error::invalid(format!("blocks.{}.agent must be codex, claude or cursor", cfg.name)))?;
    let model = cfg.str("model").unwrap_or(usual.1).to_string();
    Ok(Conductor { cfg, agent, model, paused_until: Mutex::default() })
}

// ---- Requests ----

#[derive(Debug)]
enum Trouble {
    NoKey,
    /// Seconds left of a pause Conductor asked for.
    Paused(f64),
    Http(Fail),
}

impl Trouble {
    fn message(&self) -> String {
        match self {
            Self::NoKey => "Conductor is not connected. connect(what=\"conductor\") sets it up.".into(),
            Self::Paused(seconds) => {
                format!("Conductor limits requests at the moment. Try again in {} seconds.", seconds.ceil())
            }
            Self::Http(Fail::Status { body, .. }) if body["userMessage"].as_str().is_some_and(|m| !m.is_empty()) => {
                let said = text::field(body["userMessage"].as_str().unwrap_or_default());
                format!("Conductor: {}", util::clip(&said, 200))
            }
            Self::Http(e) => e.message(TITLE),
        }
    }

    fn error(&self) -> Error {
        match self {
            Self::NoKey => Error::invalid(self.message()),
            Self::Paused(_) => Error::rate_limited(self.message()),
            Self::Http(Fail::Status { status: 404, .. }) => Error::not_found(self.message()),
            Self::Http(_) => Error::upstream(self.message()),
        }
    }

    /// No later attempt can succeed.
    fn is_lasting(&self) -> bool {
        let Self::Http(Fail::Status { status, body, .. }) = self else { return false };
        // A refused key can be replaced while the session goes on.
        !matches!(status, 401 | 403) && body["retryable"].as_bool().map_or(is_refusal(*status), |again| !again)
    }
}

fn is_refusal(status: u16) -> bool {
    (400..500).contains(&status) && !matches!(status, 408 | 429)
}

impl Conductor {
    fn pause_left(&self) -> Option<f64> {
        let until = *self.paused_until.lock().unwrap_or_else(|e| e.into_inner());
        until?.checked_duration_since(Instant::now()).map(|d| d.as_secs_f64())
    }

    async fn call(&self, app: &SharedApp, method: Method, path: &str, body: Option<Value>) -> Result<Value, Trouble> {
        if let Some(left) = self.pause_left() {
            return Err(Trouble::Paused(left));
        }
        let Key { env, value } = keys::load(app, ENV).ok_or(Trouble::NoKey)?;
        let to = format!("{}/{path}", base(&self.cfg, "api_url", BASE));
        let request = app.net.public.request(method, to).timeout(TIMEOUT).bearer_auth(&value);
        let mut request = request.header("User-Agent", "crabwire Conductor Cloud");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let done = call(request, &value, MAX_ANSWER).await;
        Key { env, value }.note(app, &self.cfg, TITLE, &done);
        if let Err(Fail::Status { status, retry_after, .. }) = &done
            && (*status == 429 || (*status == 503 && retry_after.is_some()))
        {
            let pause = Duration::from_secs_f64(retry_after.unwrap_or(60.0).clamp(0.0, 3600.0));
            *self.paused_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + pause);
        }
        done.map_err(Trouble::Http)
    }

    async fn get(&self, app: &SharedApp, path: &str) -> Result<Value, Trouble> {
        self.call(app, Method::GET, path, None).await
    }

    /// Every row of a list.
    async fn list(&self, app: &SharedApp, path: &str) -> Result<Vec<Value>, Trouble> {
        let mut rows = vec![];
        for _ in 0..MAX_PAGES {
            let mut page = self.get(app, &format!("{path}?limit={PAGE}&offset={}", rows.len())).await?;
            let Value::Array(more) = page["data"].take() else { return Err(Trouble::Http(Fail::Unreadable)) };
            let is_last = more.is_empty() || page["hasMore"] != true;
            rows.extend(more);
            if is_last {
                break;
            }
        }
        Ok(rows)
    }
}

// ---- Targets ----

fn name_of(row: &Value) -> String {
    let name = text::field(row["name"].as_str().unwrap_or_default());
    if name.is_empty() { "unnamed".into() } else { util::clip(&name, 120) }
}

/// Projects by a slug of their own; projects of the same name get a part of a hash of their id.
fn project_rows(projects: &[Value]) -> Vec<(String, Target)> {
    let slug = |p: &Value| Some(util::slugify(p["name"].as_str()?)).filter(|s| !s.is_empty());
    let known: Vec<(String, &Value)> = projects.iter().filter_map(|p| Some((id_of(&p["id"])?, p))).collect();
    let row = |(id, p): &(String, &Value)| {
        let short = &util::sha256_hex(id)[..6];
        let own = match slug(p) {
            Some(own) if known.iter().filter(|(_, other)| slug(other).as_ref() == Some(&own)).count() == 1 => own,
            Some(shared) => format!("{shared}-{short}"),
            None => format!("project-{short}"),
        };
        let target = Target {
            kind: "project".into(),
            name: name_of(p),
            slugs: vec![format!("{AGENT}-{own}")],
            id: own,
            level: Some(LEVEL.into()),
            persona: Some(json!({"id": AGENT})),
            extra: Map::from_iter([("project_id".to_string(), id.clone().into())]),
            ..Default::default()
        };
        (id.clone(), target)
    };
    known.iter().map(row).collect()
}

fn session_row(workspace: &Value, session: &Value) -> Option<Target> {
    let id = id_of(&session["id"]).filter(|_| session["archivedAt"].is_null())?;
    let url = session["deepLink"].as_str().map(|u| ("url".to_string(), u.into()));
    Some(Target {
        kind: "session".into(),
        name: format!("{} / {}", name_of(workspace), name_of(session)),
        slugs: vec![format!("{AGENT}-session-{}", &util::sha256_hex(&id)[..8])],
        id,
        level: Some(LEVEL.into()),
        persona: Some(json!({"id": AGENT})),
        extra: url.into_iter().collect(),
        ..Default::default()
    })
}

fn is_gone(workspace: &Value) -> bool {
    matches!(workspace["state"].as_str(), Some("archived" | "deleted"))
}

impl Conductor {
    /// Projects first, then as many sessions as the time allows.
    async fn discover(&self, app: &SharedApp) -> Result<Vec<Target>> {
        let end = Instant::now() + DISCOVERY;
        let late = |_| Error::upstream("Conductor did not answer in time.");
        let projects = tokio::time::timeout_at(end, self.list(app, "projects")).await.map_err(late)?;
        let mut rows: Vec<Target> =
            project_rows(&projects.map_err(|e| e.error())?).into_iter().map(|(_, target)| target).collect();
        let Ok(Ok(workspaces)) = tokio::time::timeout_at(end, self.list(app, "workspaces")).await else {
            return Ok(rows);
        };
        let sessions = |w: Value| async move {
            let id = id_of(&w["id"])?;
            let list = self.list(app, &format!("workspaces/{id}/sessions")).await.ok()?;
            Some(list.iter().filter_map(|s| session_row(&w, s)).collect::<Vec<_>>())
        };
        let alive = workspaces.into_iter().filter(|w| !is_gone(w));
        let mut found = stream::iter(alive.map(sessions)).buffered(8);
        while let Ok(Some(some)) = tokio::time::timeout_at(end, found.next()).await {
            rows.extend(some.into_iter().flatten());
        }
        Ok(rows)
    }

    async fn project_id(&self, app: &SharedApp, slug: &str) -> Result<String> {
        let projects = self.list(app, "projects").await.map_err(|e| e.error())?;
        let mut rows = project_rows(&projects).into_iter();
        let found = rows.find(|(id, target)| id == slug || target.id == slug.to_lowercase());
        found.map(|(id, _)| id).ok_or_else(|| Error::not_found("Conductor has no such project."))
    }
}

// ---- Sending ----

struct Sent {
    message: String,
    status: String,
    url: Option<String>,
}

impl Conductor {
    /// Starts a workspace. Returns its session.
    async fn start_session(&self, app: &SharedApp, slug: &str, name: &str) -> Result<(String, Option<String>)> {
        let project = self.project_id(app, slug).await?;
        let body = json!({"projectId": project, "name": name, "agent": self.agent, "model": self.model});
        let made = self.call(app, Method::POST, "workspaces", Some(body)).await.map_err(|e| match e {
            Trouble::Http(Fail::Unconfirmed) => Error::upstream(
                "Conductor did not confirm the new workspace. Look there before you try again: it may exist.",
            ),
            e => e.error(),
        })?;
        let unusable = || Trouble::Http(Fail::Unreadable).error();
        let session = id_of(&made["sessionId"]).ok_or_else(unusable)?;
        Ok((session, made["deepLink"].as_str().map(Into::into)))
    }

    async fn check_session(&self, app: &SharedApp, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(Error::not_found("Conductor has no such session."));
        }
        let session = self.get(app, &format!("sessions/{id}")).await.map_err(|e| e.error())?;
        match session["archivedAt"].is_null() && session["archived"] != true {
            true => Ok(()),
            false => Err(Error::invalid("This Conductor session is archived. Choose another one.")),
        }
    }

    /// Posts the message. The id makes a second attempt harmless, so one follows when the first is unconfirmed.
    async fn post(&self, app: &SharedApp, session: &str, message: &str) -> Result<Sent> {
        let id = uuid();
        let body = json!({"message": message, "messageId": id});
        let path = format!("sessions/{session}/messages");
        for _ in 0..2 {
            match self.call(app, Method::POST, &path, Some(body.clone())).await {
                Ok(answer) => {
                    return Ok(Sent {
                        message: id_of(&answer["messageId"]).unwrap_or(id),
                        status: answer["state"].as_str().map_or_else(|| "sent".into(), text::field),
                        url: answer["deepLink"].as_str().map(Into::into),
                    });
                }
                Err(Trouble::Http(Fail::Unconfirmed)) => {}
                Err(e) => return Err(e.error()),
            }
        }
        Ok(Sent { message: id, status: "pending".into(), url: None })
    }

    fn remember(&self, app: &SharedApp, handle: &str, session: &str, message: &str) -> Result<()> {
        let now = util::now();
        app.store.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO conductor_runs (handle, block, session, message, open, next_at, pause, deadline)
                 VALUES (?1,?2,?3,?4,1,?5,?6,?7)",
                params![handle, self.cfg.name, session, message, now + FIRST_S, FIRST_S, now + LIFE_S],
            )?;
            Ok(())
        })
    }

    /// Whether crabwire made the session. Others belong to people, whose transcripts are not read.
    fn is_ours(&self, app: &SharedApp, session: &str) -> Result<bool> {
        let sql = "SELECT 1 FROM conductor_runs WHERE block=?1 AND session=?2 LIMIT 1";
        app.store.with(|c| Ok(c.query_row(sql, [&self.cfg.name, session], |_| Ok(())).optional()?.is_some()))
    }
}

/// Random UUID, version 4.
fn uuid() -> String {
    let mut b = util::random_bytes::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex::encode(b);
    [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]].join("-")
}

fn instructed(text: &str, handle: &str) -> String {
    format!(
        "{text}\n\n[Answer with crabwire's tool: reply(conversation=\"{handle}\", text=<answer>, final=true). When you \
         do not have that tool, write your final answer as your last message in this session.]"
    )
}

// ---- Following ----

struct Run {
    handle: String,
    session: String,
    message: String,
    pause: f64,
    deadline: f64,
}

impl Run {
    fn read(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self { handle: r.get(0)?, session: r.get(1)?, message: r.get(2)?, pause: r.get(3)?, deadline: r.get(4)? })
    }
}

impl Conductor {
    /// Looks at every session whose pause is over.
    pub(super) async fn follow(&self, app: &SharedApp) -> Result<()> {
        let sql = "SELECT handle, session, message, pause, deadline FROM conductor_runs
                   WHERE block=?1 AND open=1 AND next_at<=?2 ORDER BY next_at LIMIT 50";
        let due: Vec<Run> = app.store.with(|c| {
            let mut q = c.prepare_cached(sql)?;
            Ok(q.query_map(params![self.cfg.name, util::now()], Run::read)?.collect::<rusqlite::Result<_>>()?)
        })?;
        for run in &due {
            let done = match self.look(app, run).await {
                Ok(true) => self.close(app, run),
                Ok(false) => self.later(app, run),
                Err(e) => {
                    tracing::warn!(handle = run.handle, "Conductor session: {e}");
                    self.later(app, run)
                }
            };
            if let Err(e) = done {
                tracing::warn!(handle = run.handle, "Conductor session: {e}");
            }
        }
        Ok(())
    }

    fn close(&self, app: &SharedApp, run: &Run) -> Result<()> {
        let sql = "UPDATE conductor_runs SET open=0 WHERE handle=?1";
        app.store.with(|c| Ok(c.execute(sql, [&run.handle]).map(drop)?))
    }
    fn later(&self, app: &SharedApp, run: &Run) -> Result<()> {
        let pause = (run.pause * 2.0).min(LONGEST_S);
        // The last look is at the deadline.
        let next = (util::now() + pause).min(run.deadline.max(util::now()));
        let sql = "UPDATE conductor_runs SET pause=?2, next_at=?3 WHERE handle=?1";
        app.store.with(|c| Ok(c.execute(sql, params![run.handle, pause, next]).map(drop)?))
    }

    /// True when nothing is left to follow.
    async fn look(&self, app: &SharedApp, run: &Run) -> Result<bool> {
        if !is_waiting(app, &run.handle)? {
            return Ok(true);
        }
        let fail = |text: String| async move {
            give_up(app, &self.cfg, AGENT, &run.handle, "failed", &text).await.map(|()| true)
        };
        match self.read_answer(app, run).await {
            Ok(Some(text)) => {
                answer(app, &self.cfg, AGENT, &run.handle, prompts::cut_reply(&text), true).await?;
                return Ok(true);
            }
            Ok(None) => {}
            Err(Ended::Session(text)) => return fail(text).await,
            Err(Ended::Request(e)) if e.is_lasting() => return fail(e.message()).await,
            Err(Ended::Request(e)) => tracing::debug!(handle = run.handle, "Conductor: {}", e.message()),
        }
        if util::now() < run.deadline {
            return Ok(false);
        }
        let text = "Conductor did not finish within 24 hours. crabwire stopped waiting for the answer.";
        give_up(app, &self.cfg, AGENT, &run.handle, "expired", text).await?;
        Ok(true)
    }

    async fn read_answer(&self, app: &SharedApp, run: &Run) -> Result<Option<String>, Ended> {
        let state = self.get(app, &format!("sessions/{}/status", run.session)).await?;
        let status = state["status"].as_str();
        if !matches!(status, Some("idle" | "error")) {
            return Ok(None);
        }
        let found = last_answer(&self.transcript(app, run).await?);
        let last = &state["lastError"];
        if found.is_none() && status == Some("error") && last["retryable"] != true {
            let said = [&state["errorMessage"], last, &last["userMessage"], &last["message"]];
            let said = said.into_iter().filter_map(Value::as_str).find(|s| !s.trim().is_empty());
            let said = text::field(said.unwrap_or("no reason given"));
            return Err(Ended::Session(format!("The Conductor session stopped: {}", util::clip(&said, 200))));
        }
        Ok(found)
    }

    /// Everything after our message.
    async fn transcript(&self, app: &SharedApp, run: &Run) -> Result<Vec<Value>, Trouble> {
        let (mut all, mut seen, mut after) = (vec![], HashSet::new(), run.message.clone());
        for _ in 0..MAX_PAGES {
            let path = format!("sessions/{}/messages?limit={PAGE}&after={after}", run.session);
            let mut page = self.get(app, &path).await?;
            let Value::Array(rows) = page["data"].take() else { return Err(Trouble::Http(Fail::Unreadable)) };
            let last = rows.last().and_then(|m| id_of(&m["id"]));
            all.extend(rows);
            match last.filter(|id| page["hasMore"] == true && seen.insert(id.clone())) {
                Some(last) => after = last,
                None => break,
            }
        }
        Ok(all)
    }
}

/// Why a look brought no answer.
enum Ended {
    Request(Trouble),
    /// The session stopped for good.
    Session(String),
}
impl From<Trouble> for Ended {
    fn from(e: Trouble) -> Self {
        Self::Request(e)
    }
}

/// Text of one transcript entry. Its shape depends on the coding agent.
fn text_in(content: &Value) -> String {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let shown = |p: &&Value| {
                p.is_string() || matches!(p["type"].as_str(), None | Some("text" | "output_text" | "input_text"))
            };
            let texts = parts.iter().filter(shown).map(text_in).filter(|t| !t.is_empty());
            texts.collect::<Vec<_>>().join("\n")
        }
        Value::Object(o) => {
            ["text", "content", "message"].iter().find_map(|k| o.get(*k)).map(text_in).unwrap_or_default()
        }
        _ => String::new(),
    };
    text.trim().to_string()
}

fn role_of(entry: &Value) -> Option<&str> {
    let content = &entry["content"];
    let named = [&entry["role"], &content["role"], &content["message"]["role"], &content["type"], &entry["type"]];
    named.into_iter().filter_map(Value::as_str).find_map(|r| match r {
        "assistant" | "agent" | "agent_message" | "assistant_message" => Some("assistant"),
        "user" | "user_message" => Some("user"),
        _ => None,
    })
}

/// The last assistant text before the next message a person or an agent wrote. A tool result has no text of its own.
fn last_answer(entries: &[Value]) -> Option<String> {
    let mut found = None;
    for entry in entries {
        let text = text_in(&entry["content"]);
        match role_of(entry) {
            Some("user") if !text.is_empty() => break,
            Some("assistant") if !text.is_empty() => found = Some(text),
            _ => {}
        }
    }
    found
}

// ---- Block ----

#[async_trait::async_trait]
impl Block for Conductor {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Conductor in the cloud".into(),
            kind: "sink",
            level: Level { out: Some(LEVEL), in_: None },
            speaks: SPEAKS.to_vec(),
            verbs: vec!["send"],
            targets: vec![json!({"kind": "project", "slug_from": "name"}), json!({"kind": "session"})],
            provides: json!({"agents": [{"id": AGENT, "label": TITLE}]}),
            needs: json!({"env": [ENV]}),
            config_schema: json!({
                "agent": "codex, claude or cursor; codex when not set",
                "model": "model of new workspaces; depends on the agent when not set",
            }),
            routable: true,
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        let old = "DELETE FROM conductor_runs WHERE open=0 AND deadline<?1";
        app.store.with(|c| Ok(c.execute(old, [util::now() - KEEP_S]).map(drop)?))?;
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.follow(&app).await {
                    tracing::warn!("Conductor sessions: {e}");
                }
                tokio::time::sleep(TICK).await;
            }
        });
        Ok(())
    }

    fn health(&self, app: &SharedApp, _owner: bool) -> Value {
        let mut problems: Vec<String> = keys::problem(app, &self.cfg, ENV).into_iter().collect();
        let next = (!problems.is_empty()).then_some("connect(what=\"conductor\")");
        if let Some(left) = self.pause_left() {
            problems.push(format!("Conductor limits requests for another {} seconds", left.ceil()));
        }
        json!({
            "online": problems.is_empty(), "configured": keys::load(app, ENV).is_some(), "next_step": next,
            "problems": problems,
        })
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        self.discover(app).await
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        if !out.files.is_empty() {
            return Err(Error::invalid("Conductor takes text only, no files."));
        }
        if out.text.trim().is_empty() {
            return Err(Error::invalid("text is empty"));
        }
        let text = instructed(&out.text, &out.handle);
        let (session, link, is_ours) = match out.kind.as_str() {
            "project" => {
                let first = out.title.as_deref().or(text::unframe(&out.text).lines().find(|l| !l.trim().is_empty()));
                let name = util::clip(&text::field(first.unwrap_or("crabwire")), 80);
                let (session, link) = self.start_session(app, &out.id, &name).await?;
                (session, link, true)
            }
            "session" => {
                self.check_session(app, &out.id).await?;
                (out.id.clone(), None, self.is_ours(app, &out.id)?)
            }
            _ => return Err(Error::not_found("Use a Conductor project or session.")),
        };
        let sent = self.post(app, &session, &text).await?;
        let mail = routines::mail(app, who, AGENT, &out, out.project.clone())?;
        messaging::deliver(app, mail)?;
        if is_ours {
            self.remember(app, &out.handle, &session, &sent.message)?;
        }
        Ok(json!({
            "handle": out.handle, "conversation": out.handle, "to": format!("{}:session:{session}", self.cfg.name),
            "agent": AGENT, "session_id": session, "status": sent.status, "url": sent.url.or(link), "mailbox": true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_of_projects() {
        let projects = json!([
            {"id": "p1", "name": "Web App"}, {"id": "p2", "name": "web app"}, {"id": "p3", "name": "Docs"},
            {"id": "p4", "name": "\u{6587}"}, {"id": "a/b", "name": "bad id"},
        ]);
        let rows = project_rows(projects.as_array().unwrap());
        let slugs: Vec<&str> = rows.iter().map(|(_, t)| t.id.as_str()).collect();
        assert_eq!(slugs.len(), 4);
        assert!(slugs[0].starts_with("web-app-") && slugs[1].starts_with("web-app-") && slugs[0] != slugs[1]);
        assert_eq!((slugs[2], rows[2].1.slugs[0].as_str()), ("docs", "conductor-docs"));
        assert!(slugs[3].starts_with("project-"));
    }

    #[test]
    fn transcripts_of_different_agents() {
        let claude = json!([
            {"type": "message", "content": {"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": "Looking"}]}}},
            {"type": "message", "content": {"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "content": "data"}]}}},
            {"type": "message", "content": {"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "Done."}]}}},
            {"type": "message", "content": {"type": "user", "message": {"role": "user", "content": "And now?"}}},
            {"type": "message", "content": {"type": "assistant", "message": {"content": "Not for us"}}},
        ]);
        assert_eq!(last_answer(claude.as_array().unwrap()).as_deref(), Some("Done."));
        let codex = json!([{"type": "assistant", "content": "Finished"}, {"type": "system", "content": "idle"}]);
        assert_eq!(last_answer(codex.as_array().unwrap()).as_deref(), Some("Finished"));
        assert_eq!(last_answer(&[json!({"type": "assistant", "content": []})]), None);
    }

    #[test]
    fn message_ids_are_uuids() {
        let id = uuid();
        assert_eq!(id.split('-').map(str::len).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, uuid());
    }
}
