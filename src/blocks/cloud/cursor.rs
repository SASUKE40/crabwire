//! Cursor cloud agents. Each lane is one serial conversation with Cursor; messages wait in a queue that survives
//! restarts, and results are read by polling, which a signed webhook only brings forward.

use super::{
    Cloud, answer, base,
    http::{Fail, SMALL, call, failed, id_of, unavailable, unclear},
    is_waiting,
    keys::{self, Key},
    prompt,
    sessions::broken,
    wake::TIMEOUT,
};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        agents,
        wakes::{Fired, Wake},
    },
    net, util,
};
use axum::{
    Router,
    body::Body,
    extract::{Path, State as Shared},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use rusqlite::{OptionalExtension, Row, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

const TITLE: &str = "Cursor";
const BASE: &str = "https://api.cursor.com/v1";
const MAX_RESULT: usize = 20_000;
const MAX_EVENT: usize = 64 * 1024;
const LIFE_S: f64 = 86_400.0;
/// First and longest pause between two looks at a run, without and with a webhook.
const PAUSES: [(f64, f64); 2] = [(2.0, 30.0), (30.0, 120.0)];
const TICK: Duration = Duration::from_secs(1);
const SIGNATURE: &str = "x-webhook-signature";

#[derive(Default)]
pub struct State {
    /// One post at a time for each lane.
    lanes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Agents of the block's settings with their Cursor project.
pub(super) fn agents(cfg: &BlockCfg) -> Result<BTreeMap<String, Option<String>>> {
    let path = format!("blocks.{}.cursor", cfg.name);
    let entries = match cfg.get("cursor") {
        None | Some(Value::Null) => return Ok(BTreeMap::new()),
        Some(Value::Object(entries)) => entries,
        Some(_) => return Err(Error::invalid(format!("{path} must be a mapping"))),
    };
    let entry = |(agent, entry): (&String, &Value)| {
        if !agents::valid_name(agent) {
            return Err(Error::invalid(format!("{path} has a key that is not an agent name")));
        }
        let account = match &entry["account"] {
            Value::Null => None,
            Value::String(id) if is_project(id) => Some(id.clone()),
            _ => return Err(Error::invalid(format!("{path}.{agent}.account must be bc- and a lowercase UUID"))),
        };
        Ok((agent.clone(), account))
    };
    entries.iter().filter(|(_, v)| v.is_object()).map(entry).collect()
}

/// `bc-<lowercase uuid>`
fn is_project(id: &str) -> bool {
    let Some(uuid) = id.strip_prefix("bc-") else { return false };
    uuid.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && uuid.bytes().all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Name of the key: one for each Cursor project, else the general one.
pub(super) fn env(account: Option<&str>) -> String {
    match account {
        Some(id) => format!("CURSOR_API_KEY_{}", id.to_uppercase().replace('-', "_")),
        None => "CURSOR_API_KEY".into(),
    }
}

// ---- Rows ----

struct Lane {
    lane: String,
    agent: String,
    account: Option<String>,
    /// Messages come from the owner or the owner's agents.
    owned: bool,
    /// Cursor's agent, once there is one.
    remote: Option<String>,
    secret: Vec<u8>,
}

struct Run {
    seq: i64,
    lane: String,
    handle: String,
    text: String,
    state: String,
    remote: Option<String>,
    run: Option<String>,
    hooked: bool,
    pause: f64,
    deadline: f64,
}

const RUN: &str = "seq, lane, handle, text, state, remote, run, hooked, pause, deadline";

impl Run {
    fn read(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: r.get(0)?,
            lane: r.get(1)?,
            handle: r.get(2)?,
            text: r.get(3)?,
            state: r.get(4)?,
            remote: r.get(5)?,
            run: r.get(6)?,
            hooked: r.get(7)?,
            pause: r.get(8)?,
            deadline: r.get(9)?,
        })
    }
}

fn runs(app: &SharedApp, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Run>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!("SELECT {RUN} FROM cursor_runs WHERE {filter}"))?;
        Ok(q.query_map(args, Run::read)?.collect::<rusqlite::Result<_>>()?)
    })
}

fn find_lane(app: &SharedApp, block: &str, lane: &str) -> Result<Option<Lane>> {
    let sql = "SELECT lane, agent, account, owned, remote, secret FROM cursor_lanes WHERE block=?1 AND lane=?2";
    app.store.with(|c| {
        let read = |r: &Row| {
            Ok(Lane {
                lane: r.get(0)?,
                agent: r.get(1)?,
                account: r.get(2)?,
                owned: r.get(3)?,
                remote: r.get(4)?,
                secret: r.get(5)?,
            })
        };
        Ok(c.query_row(sql, [block, lane], read).optional()?)
    })
}

fn execute(app: &SharedApp, sql: &str, args: impl rusqlite::Params) -> Result<usize> {
    app.store.with(|c| Ok(c.execute(sql, args)?))
}

fn set_state(app: &SharedApp, seq: i64, state: &str) -> Result<()> {
    execute(app, "UPDATE cursor_runs SET state=?2 WHERE seq=?1", params![seq, state]).map(drop)
}

fn seal_place(lane: &str) -> String {
    format!("cursor-webhook:{lane}")
}

// ---- Sending ----

/// What became of the attempt to give the head of a queue to Cursor.
enum Posted {
    /// Nothing to do, or it waits: an earlier run is not over, or Cursor is busy.
    Waits,
    Done,
    /// The message was not taken and has left the queue.
    Failed(i64, Fired),
}

const ARCHIVED: &str = "agent_archived";

fn code_of(body: &Value) -> Option<&str> {
    body["error"]["code"].as_str()
}

/// Why a conflict does not end by itself. Any other one means that Cursor is busy.
fn lasting(body: &Value) -> Option<&'static str> {
    match code_of(body)? {
        ARCHIVED => Some("The chat is archived in Cursor."),
        "project_archived" => Some("The project is archived in Cursor."),
        "chat_limit_reached" => Some("The project has as many open chats as Cursor allows. Archive one there first."),
        _ => None,
    }
}

fn sender_of(wake: &Wake) -> &str {
    ["agent", "id", "label"].iter().find_map(|k| wake.from[*k].as_str()).unwrap_or_default()
}

impl Cloud {
    pub(super) async fn cursor_wake(&self, app: &SharedApp, wake: &Wake) -> Fired {
        let agent = &wake.routine.agent;
        let account = match agents(&self.cfg) {
            Ok(mut known) => match known.remove(agent) {
                Some(account) => account,
                None => return unavailable(),
            },
            Err(e) => return broken(e),
        };
        let Some(key) = keys::load(app, &env(account.as_deref())) else { return unavailable() };
        let seq = match self.queue(app, wake, agent, account, &key) {
            Ok(seq) => seq,
            Err(e) => return broken(e),
        };
        self.advance(app, &seq.0, Some(seq.1)).await.unwrap_or_else(broken)
    }

    /// Puts the message at the end of its lane. Returns lane and row; a repeated message keeps its row.
    fn queue(
        &self,
        app: &SharedApp,
        wake: &Wake,
        agent: &str,
        account: Option<String>,
        key: &Key,
    ) -> Result<(String, i64)> {
        let owned = wake.trust.is_owner_level();
        let parts = json!([self.cfg.name, agent, account, wake.project, sender_of(wake), owned, key.version()]);
        let lane = util::sha256_hex(parts.to_string());
        let secret = app.sealer.seal(&seal_place(&lane), util::token(32).as_bytes());
        // Digests have no conversation, so each gets a number of its own.
        let cursor = if wake.is_digest() { (util::now() * 1e6) as i64 } else { wake.cursor };
        app.store.tx(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO cursor_lanes (lane, block, agent, account, owned, secret)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![lane, self.cfg.name, agent, account, owned, secret],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO cursor_runs (lane, handle, cursor, text, state) VALUES (?1,?2,?3,?4,'queued')",
                params![lane, wake.handle, cursor, prompt(wake)],
            )?;
            let sql = "SELECT lane, seq FROM cursor_runs WHERE handle=?1 AND cursor=?2";
            Ok(tx.query_row(sql, params![wake.handle, cursor], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })
    }

    /// Posts what the lane allows. `mine` is the message this is about; its outcome is returned.
    async fn advance(&self, app: &SharedApp, lane: &str, mine: Option<i64>) -> Result<Fired> {
        let turn = self.cursor.lanes.lock().unwrap_or_else(|e| e.into_inner()).entry(lane.into()).or_default().clone();
        let _held = turn.lock().await;
        loop {
            match self.post_next(app, lane).await? {
                Posted::Failed(seq, fired) if Some(seq) == mine => return Ok(fired),
                Posted::Failed(seq, _) => tracing::debug!(seq, "a queued Cursor message was not taken"),
                Posted::Waits | Posted::Done => break,
            }
        }
        let Some(mine) = mine else { return Ok(Fired::Ok(json!({}))) };
        let row = runs(app, "seq=?1", [mine])?.pop();
        Ok(match row {
            Some(r) if r.state == "queued" => Fired::Ok(json!({
                "note": "Cursor is still working on an earlier message. This one follows as soon as it is done.",
            })),
            Some(r) if r.state == "posting" => unclear("request_unconfirmed"),
            Some(r) => Fired::Ok(json!({"session": r.remote})),
            None => unclear("request_unconfirmed"),
        })
    }

    /// Gives the oldest waiting message of a lane to Cursor when no run is under way.
    async fn post_next(&self, app: &SharedApp, lane: &str) -> Result<Posted> {
        let busy = "lane=?1 AND state IN ('posting','running') LIMIT 1";
        if !runs(app, busy, [lane])?.is_empty() {
            return Ok(Posted::Waits);
        }
        let next = "lane=?1 AND state='queued' AND next_at<=?2 ORDER BY seq LIMIT 1";
        let Some(run) = runs(app, next, params![lane, util::now()])?.pop() else { return Ok(Posted::Waits) };
        if !run.handle.is_empty() && !is_waiting(app, &run.handle)? {
            set_state(app, run.seq, "done")?;
            return Ok(Posted::Failed(run.seq, unclear("cancelled in flight")));
        }
        let Some(to) = find_lane(app, &self.cfg.name, lane)? else { return Ok(Posted::Waits) };
        let Some(key) = keys::load(app, &env(to.account.as_deref())) else {
            return self.not_taken(app, &to, &run, unavailable(), "Its API key is missing.").await;
        };
        set_state(app, run.seq, "posting")?;
        match self.post(app, &to, &key, &run).await {
            Ok((answer, hooked)) => self.accept(app, &to, &run, &answer, hooked).await,
            Err(Fail::Status { status: 409, retry_after, body }) => {
                let why = match lasting(&body) {
                    Some(why) => why,
                    None if self.wait(app, &run, retry_after)? => return Ok(Posted::Waits),
                    None => "Cursor was busy for 24 hours.",
                };
                self.not_taken(app, &to, &run, failed("http_refused"), why).await
            }
            Err(e) => self.not_taken(app, &to, &run, e.fired(true), &e.message(TITLE)).await,
        }
    }

    /// Leaves the message in the queue for another attempt. False when Cursor has refused it for 24 hours.
    fn wait(&self, app: &SharedApp, run: &Run, asked: Option<f64>) -> Result<bool> {
        let now = util::now();
        let deadline = if run.deadline > 0.0 { run.deadline } else { now + LIFE_S };
        if now >= deadline {
            return Ok(false);
        }
        let sql = "UPDATE cursor_runs SET state='queued', next_at=?2, deadline=?3 WHERE seq=?1";
        let next = now + asked.unwrap_or(30.0).clamp(1.0, 3600.0);
        execute(app, sql, params![run.seq, next, deadline]).map(|_| true)
    }

    /// The request for one message, and whether a webhook will tell about its end.
    async fn post(&self, app: &SharedApp, to: &Lane, key: &Key, run: &Run) -> Result<(Value, bool), Fail> {
        let text = json!({"text": run.text});
        if let Some(account) = to.account.as_deref().filter(|_| to.owned) {
            let mut body = json!({"prompt": text, "conversationKey": to.lane});
            let hook = self.webhook(app, to);
            let hooked = hook.is_some();
            if let Some(hook) = hook {
                body["webhook"] = hook;
            }
            return Ok((self.send(app, key, run, &format!("projects/{account}/chats"), body).await?, hooked));
        }
        let mut body = json!({"prompt": text});
        if !to.owned {
            // Someone else's message may be looked into, but must not change anything.
            body["mode"] = "plan".into();
        }
        if let Some(agent) = &to.remote {
            match self.send(app, key, run, &format!("agents/{agent}/runs"), body.clone()).await {
                // The agent is gone, so the lane goes on with a new one.
                Err(Fail::Status { status: 404 | 410, .. }) => {}
                Err(Fail::Status { status: 409, body, .. }) if code_of(&body) == Some(ARCHIVED) => {}
                done => return done.map(|answer| (answer, false)),
            }
        }
        Ok((self.send(app, key, run, "agents", body).await?, false))
    }

    async fn send(&self, app: &SharedApp, key: &Key, run: &Run, path: &str, body: Value) -> Result<Value, Fail> {
        let request = app.net.api.post(format!("{}/{path}", self.cursor_base())).timeout(TIMEOUT).json(&body);
        let id = if run.handle.is_empty() { format!("digest-{}", run.seq) } else { run.handle.clone() };
        let done = call(request.bearer_auth(&key.value).header("Idempotency-Key", id), &key.value, SMALL).await;
        key.note(app, &self.cfg, TITLE, &done);
        done
    }

    fn cursor_base(&self) -> &str {
        base(&self.cfg, "api_url.cursor", BASE)
    }

    /// Address and secret for Cursor, when this server can be reached from outside.
    fn webhook(&self, app: &SharedApp, to: &Lane) -> Option<Value> {
        let own = app.cfg.public_url()?;
        net::check_public_url(&own).ok()?;
        let secret = String::from_utf8(app.sealer.open(&seal_place(&to.lane), &to.secret).ok()?).ok()?;
        Some(json!({"url": format!("{own}/hooks/cursor/{}/{}", self.cfg.name, to.lane), "secret": secret}))
    }

    async fn accept(&self, app: &SharedApp, to: &Lane, run: &Run, answer: &Value, hooked: bool) -> Result<Posted> {
        let started = &answer["run"];
        let remote = id_of(&started["agentId"])
            .or_else(|| id_of(&answer["agent"]["id"]))
            .or_else(|| id_of(&answer["chat"]["id"]))
            .or_else(|| to.remote.clone());
        let (Some(id), Some(remote)) = (id_of(&started["id"]), remote) else {
            return self.not_taken(app, to, run, unclear("provider_error"), "").await;
        };
        let now = util::now();
        let pause = PAUSES[usize::from(hooked)].0;
        app.store.tx(|tx| {
            tx.execute(
                "UPDATE cursor_runs SET state='running', remote=?2, run=?3, hooked=?4, pause=?5, next_at=?6, deadline=?7
                 WHERE seq=?1",
                params![run.seq, remote, id, hooked, pause, now + pause, now + LIFE_S],
            )?;
            tx.execute("UPDATE cursor_lanes SET remote=?2 WHERE lane=?1", [&to.lane, &remote])?;
            Ok(())
        })?;
        Ok(Posted::Done)
    }

    /// Takes a message out of the queue. One that had been reported as waiting gets an answer that says so, and why.
    async fn not_taken(&self, app: &SharedApp, to: &Lane, run: &Run, fired: Fired, why: &str) -> Result<Posted> {
        let waited = self.has_waited(app, run)?;
        if let Fired::Failed { permanent: false, retry_after, .. } = &fired
            && waited
            && self.wait(app, run, *retry_after)?
        {
            return Ok(Posted::Waits);
        }
        if matches!(fired, Fired::Failed { .. }) && !waited {
            // The core may try again, or the owner may ask for it.
            execute(app, "DELETE FROM cursor_runs WHERE seq=?1", [run.seq])?;
            return Ok(Posted::Failed(run.seq, fired));
        }
        set_state(app, run.seq, "done")?;
        if waited {
            let text = match &fired {
                Fired::Ambiguous { .. } => UNCONFIRMED.to_string(),
                _ => format!("Cursor did not take this message, so nothing was started. {why}"),
            };
            self.deliver(app, to, &run.handle, &text, matches!(fired, Fired::Failed { .. })).await?;
        }
        Ok(Posted::Failed(run.seq, fired))
    }

    /// Whether the wake of this message ended before it was the message's turn.
    fn has_waited(&self, app: &SharedApp, run: &Run) -> Result<bool> {
        let record = crate::core::wakes::record_for(app, &run.handle)?;
        Ok(record.is_some_and(|r| r["status"] == "fired"))
    }

    async fn deliver(&self, app: &SharedApp, to: &Lane, handle: &str, text: &str, is_final: bool) -> Result<()> {
        if handle.is_empty() {
            return Ok(());
        }
        match answer(app, &self.cfg, &to.agent, handle, text, is_final).await {
            // Refusals are lasting, e.g. a conversation that was removed.
            Err(e) if e.status < 500 && e.status != 429 => {
                tracing::warn!(handle, "result of a Cursor run not delivered: {}", e.code);
                Ok(())
            }
            done => done.map(drop),
        }
    }

    // ---- Results ----

    /// Looks at every run whose pause is over, and at queues that wait for a busy agent.
    pub(super) async fn poll(self: &Arc<Self>, app: &SharedApp) -> Result<()> {
        let mine = "lane IN (SELECT lane FROM cursor_lanes WHERE block=?2)";
        let due = format!("state='running' AND next_at<=?1 AND {mine} ORDER BY next_at LIMIT 50");
        let due = runs(app, &due, params![util::now(), self.cfg.name])?;
        futures::future::join_all(due.iter().map(|run| self.look(app, run))).await;
        let waiting = format!("state='queued' AND next_at>0 AND next_at<=?1 AND {mine} ORDER BY seq LIMIT 50");
        let waiting = runs(app, &waiting, params![util::now(), self.cfg.name])?;
        for run in &waiting {
            self.go_on(app, &run.lane).await;
        }
        Ok(())
    }

    /// Posts the next message of a lane apart from the poll, which must not wait for it.
    async fn go_on(&self, app: &SharedApp, lane: &str) {
        let Err(e) = self.advance(app, lane, None).await else { return };
        tracing::warn!("queue of a Cursor agent: {e}");
        let sql = "UPDATE cursor_runs SET next_at=?2 WHERE lane=?1 AND state='queued'";
        if let Err(e) = execute(app, sql, params![lane, util::now() + 30.0]) {
            tracing::warn!("queue of a Cursor agent: {e}");
        }
    }

    async fn look(&self, app: &SharedApp, run: &Run) {
        match self.check(app, run).await {
            Ok(false) => {}
            Ok(true) => self.go_on(app, &run.lane).await,
            Err(e) => {
                tracing::warn!(handle = run.handle, "Cursor run: {e}");
                if let Err(e) = self.later(app, run, None) {
                    tracing::warn!("Cursor run: {e}");
                }
            }
        }
    }

    fn later(&self, app: &SharedApp, run: &Run, asked: Option<f64>) -> Result<()> {
        let pause = (run.pause * 2.0).min(PAUSES[usize::from(run.hooked)].1);
        let sql = "UPDATE cursor_runs SET pause=?2, next_at=?3 WHERE seq=?1";
        execute(app, sql, params![run.seq, pause, util::now() + asked.unwrap_or(pause).clamp(pause, 3600.0)]).map(drop)
    }

    /// Asks for the state of one run. True when it is over.
    async fn check(&self, app: &SharedApp, run: &Run) -> Result<bool> {
        let Some(to) = find_lane(app, &self.cfg.name, &run.lane)? else {
            set_state(app, run.seq, "done")?;
            return Ok(false);
        };
        let (remote, id) = (run.remote.as_deref().unwrap_or_default(), run.run.as_deref().unwrap_or_default());
        let key = keys::load(app, &env(to.account.as_deref()));
        let found = match &key {
            None => Err(Fail::Connect),
            Some(key) => {
                let address = format!("{}/agents/{remote}/runs/{id}", self.cursor_base());
                let request = app.net.api.get(address).timeout(TIMEOUT).bearer_auth(&key.value);
                let found = call(request, &key.value, SMALL).await;
                key.note(app, &self.cfg, TITLE, &found);
                found
            }
        };
        let text = match found {
            Ok(answer) => match answer["status"].as_str().or_else(|| answer["run"]["status"].as_str()) {
                Some("FINISHED") => Some(result_of(&answer)),
                Some(end @ ("ERROR" | "CANCELLED" | "EXPIRED")) => {
                    Some(format!("Cursor ended this run without a result. Its status is {end}."))
                }
                _ => None,
            },
            Err(Fail::Status { status: 404 | 410, .. }) => Some("Cursor no longer knows this run.".to_string()),
            Err(Fail::Status { retry_after: Some(seconds), .. }) if util::now() < run.deadline => {
                self.later(app, run, Some(seconds))?;
                return Ok(false);
            }
            Err(_) => None,
        };
        let text = match text {
            Some(text) => text,
            None if util::now() < run.deadline => {
                self.later(app, run, None)?;
                return Ok(false);
            }
            None => "Cursor did not finish this run within 24 hours. crabwire stopped waiting for it.".into(),
        };
        self.deliver(app, &to, &run.handle, &text, true).await?;
        set_state(app, run.seq, "done")?;
        Ok(true)
    }
}

const UNCONFIRMED: &str = "crabwire lost the connection while it passed this message to Cursor. Cursor may or may not \
                           have started on it, so it was not sent again.";

fn result_of(answer: &Value) -> String {
    let text = answer["result"].as_str().or_else(|| answer["run"]["result"].as_str()).unwrap_or_default().trim();
    match text.is_empty() {
        true => "Cursor finished this run without a text answer.".into(),
        false => text.chars().take(MAX_RESULT).collect(),
    }
}

/// Reports messages that were on their way when the last process ended, then starts polling.
pub(super) fn start(block: Arc<Cloud>, app: SharedApp) -> Result<()> {
    let has_lanes = "SELECT 1 FROM cursor_lanes WHERE block=?1 LIMIT 1";
    let has_lanes = app.store.with(|c| Ok(c.query_row(has_lanes, [&block.cfg.name], |_| Ok(())).optional()?))?;
    // A new agent comes with new settings, which start the block again.
    if has_lanes.is_none() && agents(&block.cfg)?.is_empty() {
        return Ok(());
    }
    tokio::spawn(async move {
        if let Err(e) = report_lost(&block, &app).await {
            tracing::warn!("interrupted Cursor runs: {e}");
        }
        loop {
            if let Err(e) = block.poll(&app).await {
                tracing::warn!("Cursor runs: {e}");
            }
            tokio::time::sleep(TICK).await;
        }
    });
    Ok(())
}

pub(super) async fn report_lost(block: &Cloud, app: &SharedApp) -> Result<()> {
    let mine = "lane IN (SELECT lane FROM cursor_lanes WHERE block=?1)";
    let lost = runs(app, &format!("state='posting' AND {mine} ORDER BY seq"), [&block.cfg.name])?;
    for run in &lost {
        if let Some(to) = find_lane(app, &block.cfg.name, &run.lane)? {
            block.deliver(app, &to, &run.handle, UNCONFIRMED, false).await?;
        }
        set_state(app, run.seq, "done")?;
    }
    let old = format!("DELETE FROM cursor_runs WHERE state='done' AND deadline<?2 AND {mine}");
    execute(app, &old, params![block.cfg.name, util::now() - 30.0 * LIFE_S])?;
    // Whatever waited behind a finished or lost run can go now.
    let waiting = format!("UPDATE cursor_runs SET next_at=1 WHERE state='queued' AND next_at=0 AND {mine}");
    execute(app, &waiting, [&block.cfg.name]).map(drop)
}

// ---- Webhook ----

#[derive(Deserialize)]
struct Event {
    event: String,
    status: String,
    id: String,
    #[serde(rename = "runId")]
    run_id: String,
    chat: Chat,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chat {
    id: String,
    project_id: String,
    conversation_key: String,
}

/// Each block serves the path with its own name, so an unknown block has no route.
pub(super) fn routes(block: &str) -> Router<SharedApp> {
    let name = block.to_string();
    let path = format!("/hooks/cursor/{block}/{{lane}}");
    let take = move |Shared(app): Shared<SharedApp>, Path(lane): Path<String>, headers: HeaderMap, body: Body| async move {
        receive(&app, &name, &lane, &headers, body).await
    };
    Router::new().route(&path, post(take))
}

async fn receive(app: &SharedApp, block: &str, lane: &str, headers: &HeaderMap, body: Body) -> StatusCode {
    if lane.len() != 64 || !lane.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return StatusCode::NOT_FOUND;
    }
    let Ok(body) = axum::body::to_bytes(body, MAX_EVENT).await else { return StatusCode::PAYLOAD_TOO_LARGE };
    let to = match find_lane(app, block, lane) {
        Ok(to) => to,
        Err(e) => {
            tracing::error!("Cursor webhook: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };
    let Some(to) = to.filter(|to| is_signed(app, to, headers, &body)) else { return StatusCode::UNAUTHORIZED };
    let Some(run) = serde_json::from_slice::<Event>(&body).ok().and_then(|e| e.about(&to)) else {
        return StatusCode::BAD_REQUEST;
    };
    // The event proves little about the result, so it only makes the next look come at once.
    let sql = "UPDATE cursor_runs SET next_at=0 WHERE lane=?1 AND run=?2 AND state='running'";
    if let Err(e) = execute(app, sql, [lane, &run]) {
        tracing::error!("Cursor webhook: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::NO_CONTENT
}

impl Event {
    /// The run, when this is a valid event of the lane.
    fn about(self, to: &Lane) -> Option<String> {
        let valid = self.event == "statusChange"
            && matches!(self.status.as_str(), "FINISHED" | "ERROR")
            && [&self.id, &self.run_id, &self.chat.id].iter().all(|id| !id.is_empty())
            && Some(&self.chat.project_id) == to.account.as_ref()
            && self.chat.conversation_key == to.lane;
        valid.then_some(self.run_id)
    }
}

fn is_signed(app: &SharedApp, to: &Lane, headers: &HeaderMap, body: &[u8]) -> bool {
    let given = headers.get(SIGNATURE).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("sha256="));
    let given = given.and_then(|v| hex::decode(v).ok());
    let secret = app.sealer.open(&seal_place(&to.lane), &to.secret).ok();
    given.zip(secret).is_some_and(|(given, secret)| util::ct_eq(given, util::hmac_sha256(&secret, body)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        let read = |raw: Value| agents(&BlockCfg { name: "cs".into(), kind: "cloud-session".into(), raw });
        let id = "bc-0f3a9c1b-e27d-4456-8a1b-0123456789ab";
        let found = read(json!({"cursor": {"cursor": {"account": null}, "coder": {"account": id}}})).unwrap();
        assert_eq!(found.into_iter().collect::<Vec<_>>(), [("coder".into(), Some(id.into())), ("cursor".into(), None)]);
        for bad in [json!([]), json!({"Bad!": {}}), json!({"a": {"account": "bc-1"}}), json!({"a": {"account": 1}})] {
            assert!(read(json!({"cursor": bad})).is_err());
        }
        assert_eq!(env(Some(id)), "CURSOR_API_KEY_BC_0F3A9C1B_E27D_4456_8A1B_0123456789AB");
        assert_eq!(env(None), "CURSOR_API_KEY");
    }
}
