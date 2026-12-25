//! `ade`: sessions of agent desktop apps (section 12).
//!
//! An app is reached, in this order, over its own API when the owner approved that, by its command line as a
//! manifest describes it, and by a driver written for it here.

use super::{
    Capability, Ctx, Job, NoJob, Shared, action, exact_args, fail, manifest as describe,
    proc::Env,
    shared::{
        Prompt, Session, TEXT_LIMIT, WAKE_TTL, already_waiting, blocked, list_action, listing, lock, not_running,
        printable, prompt_action, session_events,
    },
    unknown_action,
};
use crate::{Error, Result};
use futures::{FutureExt, future::BoxFuture};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

mod aoe;
mod cmux;
mod declared;
mod maestro;
mod manifest;
mod orca;
mod paseo;
mod vibe;

const PROMPTS: usize = 8;
const REPLACE_AFTER: Duration = Duration::from_secs(30);
/// The server waits 5 s for a list, so one slow app must not cost the others.
const LIST_LIMIT: Duration = Duration::from_secs(4);

pub fn all() -> Vec<Arc<dyn Capability>> {
    vec![Arc::new(Ade::new(Env::process(), super::shared().clone()))]
}

/// Why a driver failed.
#[derive(Debug)]
enum Fault {
    /// The app could not be reached and got nothing; another driver may try.
    Down(Error),
    Failed(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Self::Failed(e)
    }
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        let (Fault::Down(e) | Fault::Failed(e)) = fault;
        e
    }
}

/// What follows a delivered prompt.
enum Answer {
    /// The app does not tell; the agent's hooks may.
    Unknown,
    /// Resolves to the final answer, or to `None` when there will be none.
    Later(BoxFuture<'static, Option<String>>),
}

#[async_trait::async_trait]
trait Driver: Send + Sync {
    fn name(&self) -> &str;
    async fn installed(&self) -> bool {
        true
    }
    async fn list(&self) -> Result<Vec<Session>, Fault>;
    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault>;
    /// Starts a session and returns it.
    async fn create(&self, _cwd: &str, _provider: &str) -> Result<Session, Fault> {
        Err(fail("This app cannot start sessions from here.").into())
    }
}

/// Finds the target of a prompt and checks that it can take one. `lenient` states are allowed too.
fn target<'a>(sessions: &'a [Session], prompt: &Prompt, lenient: &[&str]) -> Result<&'a Session> {
    let session = sessions.iter().find(|s| s.session == prompt.session).ok_or_else(not_running)?;
    match session.state.as_str() {
        "idle" | "done" => Ok(session),
        state if lenient.contains(&state) => Ok(session),
        "blocked" => Err(blocked()),
        _ => Err(fail("This session is busy. Try again when it is idle.")),
    }
}

/// The message an agent is writing; when its turn ends, that is the answer.
#[derive(Default)]
struct LastMessage {
    text: String,
    id: Value,
    interrupted: bool,
}

impl LastMessage {
    /// Adds a piece. A new id, or anything in between, starts a new message.
    fn push(&mut self, id: &Value, piece: &str) {
        if self.interrupted || self.id != *id {
            self.text.clear();
            self.id = id.clone();
            self.interrupted = false;
        }
        let room = TEXT_LIMIT.saturating_sub(self.text.chars().count());
        self.text.extend(piece.chars().take(room));
    }

    fn interrupt(&mut self) {
        self.interrupted = true;
    }
}

/// Starts work whose result is the answer. A failure in the first moments is returned, so that a prompt that
/// was not delivered is not acknowledged.
async fn begin(work: impl Future<Output = Result<String>> + Send + 'static) -> Result<Answer, Fault> {
    let mut work = Box::pin(work);
    match tokio::time::timeout(Duration::from_secs(2), &mut work).await {
        Ok(result) => Ok(Answer::Later(std::future::ready(Some(result?)).boxed())),
        Err(_) => Ok(Answer::Later(async move { work.await.ok() }.boxed())),
    }
}

/// Sessions with a prompt of ours: being sent, or not answered yet.
#[derive(Default)]
struct Turns {
    active: Mutex<(u64, HashMap<String, u64>)>,
}

struct Slot {
    turns: Arc<Turns>,
    key: String,
    id: u64,
}

impl Turns {
    fn claim(self: &Arc<Self>, key: &str, shared: &Shared, replace: bool) -> Result<Slot> {
        let mut active = lock(&self.active);
        if active.1.contains_key(key) {
            let old = shared.wake(key).filter(|w| replace && w.at.elapsed() >= REPLACE_AFTER);
            shared.consume(&*old.ok_or_else(already_waiting)?);
        } else if active.1.len() >= PROMPTS {
            return Err(fail("Too many app sessions are working on messages. Try again later."));
        }
        active.0 += 1;
        let id = active.0;
        active.1.insert(key.into(), id);
        Ok(Slot { turns: self.clone(), key: key.into(), id })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut active = lock(&self.turns.active);
        if active.1.get(&self.key) == Some(&self.id) {
            active.1.remove(&self.key);
        }
    }
}

pub struct Ade {
    env: Env,
    shared: Arc<Shared>,
    turns: Arc<Turns>,
    declared: OnceLock<declared::Loaded>,
}

impl Ade {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, turns: Arc::default(), declared: OnceLock::new() }
    }

    fn declared(&self) -> &declared::Loaded {
        self.declared.get_or_init(|| declared::load(&self.env))
    }

    /// Drivers for the APIs the owner approved.
    async fn direct(&self, job: &dyn Job) -> Result<Vec<Box<dyn Driver>>> {
        let settings = job.claim("ade-settings").await?;
        let approved = |name: &str| {
            let entry = settings.get(name)?.as_object()?;
            Some(entry.get("credential").and_then(Value::as_str).unwrap_or_default().to_string())
        };
        let mut out: Vec<Box<dyn Driver>> = vec![];
        if approved("cmux").is_some() {
            out.push(Box::new(cmux::Cmux::new(&self.env)));
        }
        if let Some(password) = approved("paseo") {
            out.push(Box::new(paseo::Paseo::new(password)));
        }
        if let Some(token) = approved("agent-of-empires") {
            out.push(Box::new(aoe::Aoe::new(&self.env, token)));
        }
        Ok(out)
    }

    fn builtin(&self) -> [Box<dyn Driver>; 3] {
        [
            Box::new(orca::Orca::new(&self.env)),
            Box::new(maestro::Maestro::new(&self.env)),
            Box::new(vibe::Vibe::new(&self.env)),
        ]
    }

    /// Asks every app at once. Returns the sessions and why some apps could not be asked.
    async fn discover(&self, job: &dyn Job) -> Result<(Vec<Session>, Map<String, Value>)> {
        let direct = self.direct(job).await?;
        let builtin = self.builtin();
        let declared = self.declared();
        let by_name = |name: &str| declared.drivers.iter().find(|d| d.name() == name);
        let approved = direct.iter().map(|api| async move {
            let command = by_name(api.name()).map(|d| d as &dyn Driver);
            (api.name(), listed(&**api, command).await)
        });
        let others = declared.drivers.iter().map(|d| d as &dyn Driver).chain(builtin.iter().map(|d| &**d));
        let others = others.filter(|d| !direct.iter().any(|api| api.name() == d.name())).map(|driver| async move {
            let result = if driver.installed().await { listed(driver, None).await } else { Ok(vec![]) };
            (driver.name(), result)
        });
        let (approved, others) = tokio::join!(futures::future::join_all(approved), futures::future::join_all(others));
        let mut sessions: Vec<Session> = vec![];
        let mut failed: Map<String, Value> =
            declared.refused.iter().map(|(name, why)| (name.clone(), why.as_str().into())).collect();
        for (name, result) in approved.into_iter().chain(others) {
            match result {
                Ok(found) => sessions.extend(found),
                Err(fault) => {
                    failed.entry(name).or_insert_with(|| Error::from(fault).message.into());
                }
            }
        }
        Ok((sessions, failed))
    }

    async fn list(&self, ctx: &Ctx, job: &dyn Job) -> Result<Value> {
        let (sessions, failed) = self.discover(job).await?;
        let mut out = listing(&sessions);
        if !failed.is_empty() {
            out["unavailable"] = failed.clone().into();
        }
        // The sessions of an app that did not answer have not ended.
        self.shared.sync_later(ctx, "ade", sessions, move |harness| !failed.contains_key(harness));
        Ok(out)
    }

    async fn prompt(&self, ctx: &Ctx, job: &dyn Job, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, Some("harness"), &[])?;
        if prompt.agent != prompt.extra {
            return Err(fail("Pass the same name as agent and harness."));
        }
        let app = prompt.extra.as_str();
        let direct = self.direct(job).await?;
        let builtin = self.builtin();
        let command = self.declared().drivers.iter().find(|d| d.name() == app);
        let key = format!("ade:{app}:{}", prompt.session);
        let own = builtin.iter().find(|d| d.name() == app && own_id(&prompt.session));
        let api = direct.iter().find(|d| d.name() == app);
        let slot = self.turns.claim(&key, &self.shared, own.is_none() && command.is_some())?;
        let answer = match (own, api, command) {
            (Some(own), ..) => own.prompt(&prompt).await,
            (None, Some(api), command) => match (api.prompt(&prompt).await, command) {
                (Err(Fault::Down(_)), Some(command)) if command.installed().await => command.prompt(&prompt).await,
                (result, _) => result,
            },
            (None, None, Some(command)) if command.installed().await => command.prompt(&prompt).await,
            _ => return Err(not_running()),
        };
        if let Answer::Later(answer) = answer? {
            self.follow(ctx, &key, slot, &prompt, answer);
        }
        Ok(json!({"delivered": true}))
    }

    fn follow(&self, ctx: &Ctx, key: &str, slot: Slot, prompt: &Prompt, answer: BoxFuture<'static, Option<String>>) {
        let wake = self.shared.register("ade", vec![key.into()], prompt);
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let replaced = async {
                while shared.alive(&wake) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            tokio::select! {
                text = tokio::time::timeout(WAKE_TTL, answer) => {
                    shared.answer(&ctx, &wake, &text.ok().flatten().unwrap_or_default());
                }
                () = replaced => {}
            }
        });
    }

    async fn create(&self, job: &dyn Job, args: &Value) -> Result<Value> {
        let map = exact_args(args, &["harness", "cwd", "provider"])?;
        let get = |key: &str| {
            let value = map[key].as_str().filter(|v| !v.trim().is_empty() && printable(v) && v.len() <= 4096);
            value.ok_or_else(|| fail(format!("Pass {key} as a short printable text.")))
        };
        let (harness, cwd, provider) = (get("harness")?, get("cwd")?, get("provider")?);
        if !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir() {
            return Err(fail("Pass cwd as the full path of a folder on this computer."));
        }
        let direct = self.direct(job).await?;
        let api = direct.iter().find(|d| d.name() == harness);
        let api = api.ok_or_else(|| fail("Approve this app's API first; sessions can only be started through it."))?;
        Ok(api.create(cwd, provider).await?.payload())
    }
}

/// The sessions of one app. `fallback` is asked when the app cannot be reached.
async fn listed(driver: &dyn Driver, fallback: Option<&dyn Driver>) -> Result<Vec<Session>, Fault> {
    let list = async {
        match (driver.list().await, fallback) {
            (Err(Fault::Down(_)), Some(other)) if other.installed().await => other.list().await,
            (result, _) => result,
        }
    };
    tokio::time::timeout(LIST_LIMIT, list).await.unwrap_or_else(|_| Err(fail("The app took too long.").into()))
}

/// Ids made by the drivers written here.
fn own_id(session: &str) -> bool {
    ["start-", "chat-", "provider-"].iter().any(|p| session.starts_with(p)) || vibe::is_session(session)
}

#[async_trait::async_trait]
impl Capability for Ade {
    fn name(&self) -> &'static str {
        "ade"
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let text = json!({"type": "string"});
        let create = action(
            "Start a session in an app whose API the owner approved.",
            json!({"harness": text, "cwd": text, "provider": text}),
        );
        let actions = json!({"list": list_action(), "prompt": prompt_action(Some("harness")), "create": create});
        let about = "See and message sessions of agent desktop apps.";
        Some(describe("1", "Agent apps", about, actions, &session_events("ade")))
    }

    async fn run(&self, _ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("ade");
        std::future::pending().await
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        self.invoke_job(ctx, &NoJob, action, args).await
    }

    async fn invoke_job(&self, ctx: &Ctx, job: &dyn Job, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                self.list(ctx, job).await
            }
            "prompt" => self.prompt(ctx, job, &args).await,
            "create" => self.create(job, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("ade")
    }
}

#[cfg(all(test, unix))]
mod tests;
