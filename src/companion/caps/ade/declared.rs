//! Drivers that run an app's command line as its manifest says.

use super::{
    Answer, Driver, Fault, begin,
    manifest::{self, Command, Found, Holes, Manifest},
    target,
};
use crate::{
    Result,
    companion::caps::{
        data, fail,
        proc::{Env, RunError, Spec},
        shared::{Prompt, Session, printable, unexpected, valid_agent, valid_session},
    },
};
use futures::FutureExt;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const BUNDLED: &[&str] = &[
    include_str!("apps/agent-of-empires.json"),
    include_str!("apps/bb.json"),
    include_str!("apps/claude-squad.json"),
    include_str!("apps/cmux.json"),
    include_str!("apps/emdash.json"),
    include_str!("apps/maestro.json"),
    include_str!("apps/orca.json"),
    include_str!("apps/orchestrator.json"),
    include_str!("apps/paradev.json"),
    include_str!("apps/paseo.json"),
    include_str!("apps/traycer.json"),
];
const OUTPUT_LIMIT: usize = 12_000;
const READ_LIMIT: usize = 2 << 20;

pub struct Loaded {
    pub drivers: Vec<Declared>,
    /// Names of manifests that were not accepted, and why.
    pub refused: Vec<(String, String)>,
}

/// The bundled drivers and those the user added.
pub fn load(env: &Env) -> Loaded {
    let mut loaded = Loaded { drivers: vec![], refused: vec![] };
    for text in BUNDLED {
        match manifest::parse(text.as_bytes()) {
            Ok(manifest) => loaded.drivers.push(Declared::new(env, manifest)),
            Err(problem) => tracing::error!(problem, "a bundled app manifest is not valid"),
        }
    }
    for (file, text) in user_files(env) {
        let name = Some(file).filter(|f| valid_agent(f)).unwrap_or_else(|| "manifest".into());
        let manifest = text.and_then(|t| manifest::parse(&t)).and_then(|m| {
            let taken = !manifest::free_name(&m.name) || loaded.drivers.iter().any(|d| d.app.manifest.name == m.name);
            if taken { Err("The name is already taken.") } else { Ok(m) }
        });
        match manifest {
            Ok(manifest) => loaded.drivers.push(Declared::new(env, manifest)),
            Err(problem) => loaded.refused.push((name, format!("The app manifest was not accepted. {problem}"))),
        }
    }
    loaded
}

type File = (String, Result<Vec<u8>, &'static str>);

/// Manifests in the user's folder. Only files that nobody else can change are read, as they name programs to run.
#[cfg(unix)]
fn user_files(env: &Env) -> Vec<File> {
    use crate::companion::caps::proc::private;
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let folder = env.config_home().join("crabwire/ade");
    let Ok(meta) = std::fs::symlink_metadata(&folder) else { return vec![] };
    if !meta.is_dir() || !private(&meta, 0o700) {
        return vec![("manifest".into(), Err("The folder must be yours and have mode 0700."))];
    }
    let read = |path: &std::path::Path| -> Option<Vec<u8>> {
        let options =
            std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
        let file = options.ok()?;
        let meta = file.metadata().ok()?;
        let mut text = vec![];
        (meta.is_file() && private(&meta, 0o600) && meta.len() <= 32 << 10).then_some(())?;
        file.take(32 << 10).read_to_end(&mut text).ok()?;
        Some(text)
    };
    let entries = std::fs::read_dir(&folder).into_iter().flatten().filter_map(|e| Some(e.ok()?.path()));
    let mut paths: Vec<_> = entries.filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    paths.sort();
    let file = |path: &std::path::PathBuf| {
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        (name, read(path).ok_or("The file must be yours, have mode 0600 and be at most 32 KiB."))
    };
    paths.iter().take(64).map(file).collect()
}
#[cfg(not(unix))]
fn user_files(_env: &Env) -> Vec<File> {
    vec![]
}

pub struct Declared {
    app: Arc<App>,
    found: AtomicBool,
    /// Held while a prompt is delivered, as apps share things such as a paste buffer.
    sending: tokio::sync::Mutex<()>,
}

struct App {
    env: Env,
    manifest: Manifest,
}

/// The session the companion itself runs in.
struct Caller {
    known: Option<String>,
    /// The listed session that is the caller.
    session: Option<String>,
}

struct Target {
    session: Session,
    bound: Holes,
}

impl Declared {
    fn new(env: &Env, manifest: Manifest) -> Self {
        let app = Arc::new(App { env: env.clone(), manifest });
        Self { app, found: AtomicBool::new(false), sending: tokio::sync::Mutex::new(()) }
    }
}

impl App {
    fn spec(&self, command: &Command, holes: &Holes, limit: usize) -> Result<Spec> {
        let m = &self.manifest;
        let mut words = command.words(holes).ok_or_else(|| self.no_caller())?;
        if let Some(other) = m.linux_executable.as_ref().filter(|_| cfg!(target_os = "linux"))
            && words[0] == m.available.program()
        {
            words[0] = other.clone();
        }
        let program = self.env.which(&words[0]).ok_or_else(|| fail("The app is not installed."))?;
        let variables: Vec<&str> = m.environment.iter().chain(&m.caller_env).map(String::as_str).collect();
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        Ok(Spec::new(program, &args).env(self.env.child(&variables)).timeout(command.seconds).limit(limit))
    }

    /// Runs a command and checks its output, which is parsed when anything reads it.
    async fn run(&self, command: &Command, holes: &Holes, limit: usize, reads: bool) -> Result<Value> {
        let mut spec = self.spec(command, holes, limit)?;
        if command.stdin.is_some() {
            spec = spec.stdin(holes.get("text").cloned().unwrap_or_default());
        }
        let out = spec.run().await.map_err(|e| {
            fail(match e {
                RunError::Start => "The app's program could not be started.",
                RunError::Timeout => "The app took too long.",
                RunError::TooLarge => "The app sent too much data.",
            })
        })?;
        if out.code != Some(0) {
            return Err(fail("The app reported an error."));
        }
        if !reads && command.expect.is_empty() {
            return Ok(Value::Null);
        }
        let document = command.parse(&out.stdout).ok_or_else(|| unexpected("The app"))?;
        if manifest::holds(&document, &command.expect, holes) {
            Ok(document)
        } else {
            Err(fail("The app cannot do this now."))
        }
    }

    fn no_caller(&self) -> crate::Error {
        let message = self.manifest.caller_error.as_deref();
        fail(message.unwrap_or("The companion does not run inside this app."))
    }

    async fn caller(&self) -> Result<Caller> {
        let m = &self.manifest;
        let known = m.caller_env.as_ref().and_then(|v| self.env.get(v)).map(String::from);
        let Some(value) = &known else {
            let optional = m.caller_error.is_none() || m.without_caller.is_some();
            return if optional { Ok(Caller { known, session: None }) } else { Err(self.no_caller()) };
        };
        let Some(command) = &m.caller_session else { return Ok(Caller { session: known.clone(), known }) };
        let holes = Holes::from([("caller".to_string(), value.clone())]);
        // A companion that runs outside the app's sessions is none of them.
        let session = self.run(command, &holes, OUTPUT_LIMIT, true).await.ok();
        let session = session.and_then(|s| data::text_at(&s, command.session.as_deref()?));
        Ok(Caller { known, session })
    }

    async fn targets(&self, caller: &Caller) -> Result<Vec<Target>> {
        let holes: Holes = caller.known.iter().map(|c| ("caller".to_string(), c.clone())).collect();
        let list = &self.manifest.list;
        let document = self.run(list, &holes, OUTPUT_LIMIT, true).await?;
        let rows =
            data::at(&document, &list.sessions).and_then(Value::as_array).ok_or_else(|| unexpected("The app"))?;
        let mut seen = BTreeSet::new();
        let targets = rows
            .iter()
            .filter_map(|row| self.target(row, &holes))
            .filter(|t| Some(&t.session.session) != caller.session.as_ref() && seen.insert(t.session.session.clone()));
        Ok(targets.collect())
    }

    fn target(&self, row: &Value, holes: &Holes) -> Option<Target> {
        let list = &self.manifest.list;
        let present = |path: &String| match data::at(row, path) {
            None | Some(Value::Null) => false,
            Some(value) => value != "",
        };
        // Words that start with a dash could be taken for options.
        let word =
            |path: &str| data::text_at(row, path).filter(|v| !v.starts_with('-') && printable(v) && v.len() <= 1024);
        (manifest::holds(row, &list.filter, holes) && list.present.iter().all(present)).then_some(())?;
        let id = word(list.id.as_deref()?).filter(|id| valid_session(id))?;
        let bound = list.bind.iter().map(|(name, path)| Some((name.clone(), word(path)?))).collect::<Option<_>>()?;
        let text = |path: &Option<String>| path.as_ref().and_then(|p| data::text_at(row, p)).unwrap_or_default();
        let state = list.state.as_ref().and_then(|p| data::at(row, p)).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        let state = state.and_then(|s| list.states.get(&s).cloned()).unwrap_or_default();
        let name = &self.manifest.name;
        let session = Session::new(name, &id, name, &state).name(&text(&list.name)).dir(&text(&list.dir));
        Some(Target { session, bound })
    }

    /// Asks for the answer until there is one.
    async fn follow(&self, read: &Command, reply: &manifest::Reply, holes: Holes) -> Option<String> {
        let mut delay = 1;
        loop {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(30);
            let ready = match &self.manifest.wait {
                Some(wait) => self.run(wait, &holes, OUTPUT_LIMIT, false).await.is_ok(),
                None => true,
            };
            if !ready {
                continue;
            }
            let Ok(document) = self.run(read, &holes, READ_LIMIT, true).await else { continue };
            match reply.find(&document, &holes) {
                Found::Text(text) => return Some(text),
                Found::Never => return None,
                Found::NotYet => {}
            }
        }
    }
}

#[async_trait::async_trait]
impl Driver for Declared {
    fn name(&self) -> &str {
        &self.app.manifest.name
    }

    async fn installed(&self) -> bool {
        if !self.found.load(Ordering::Relaxed) {
            let probe = self.app.run(&self.app.manifest.available, &Holes::new(), OUTPUT_LIMIT, false).await;
            self.found.store(probe.is_ok(), Ordering::Relaxed);
        }
        self.found.load(Ordering::Relaxed)
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        let caller = self.app.caller().await?;
        Ok(self.app.targets(&caller).await?.into_iter().map(|t| t.session).collect())
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let m = &self.app.manifest;
        let caller = self.app.caller().await?;
        let targets = self.app.targets(&caller).await?;
        // An app that does not tell the state decides by itself, or with `check`.
        let lenient: &[&str] = match &m.list.state {
            None => &["unknown"],
            // Its tabs queue messages.
            Some(_) if m.name == "maestro" => &["working"],
            Some(_) => &[],
        };
        let sessions: Vec<Session> = targets.iter().map(|t| t.session.clone()).collect();
        target(&sessions, prompt, lenient)?;
        let mut holes: Holes =
            targets.into_iter().find(|t| t.session.session == prompt.session).map(|t| t.bound).unwrap_or_default();
        holes.insert("session".into(), prompt.session.clone());
        holes.extend(caller.known.as_ref().map(|c| ("caller".to_string(), c.clone())));

        let sending = self.sending.lock().await;
        if let Some(check) = &m.check {
            self.app.run(check, &holes, OUTPUT_LIMIT, false).await?;
        }
        holes.insert("text".into(), prompt.text.clone());
        let alone = caller.known.is_none() && m.without_caller.is_some();
        let app = self.app.clone();
        if self.app.send(alone).reply.is_some() {
            drop(sending);
            return begin(async move {
                let send = app.send(alone);
                let document = app.run(send, &holes, READ_LIMIT, true).await?;
                match send.reply.as_ref().map(|r| r.find(&document, &holes)) {
                    Some(Found::Text(text)) => Ok(text),
                    _ => Ok(String::new()),
                }
            })
            .await;
        }
        let send = self.app.send(alone);
        let document = self.app.run(send, &holes, OUTPUT_LIMIT, send.receipt.is_some()).await?;
        drop(sending);
        if m.read.is_none() {
            return Ok(Answer::Unknown);
        }
        // The message is delivered, so from here on a problem only means that there is no answer.
        let receipt = send.receipt.as_ref().map(|path| data::text_at(&document, path));
        match receipt {
            Some(None) => return Ok(Answer::Unknown),
            Some(Some(receipt)) => holes.insert("receipt".into(), receipt),
            None => None,
        };
        Ok(Answer::Later(async move { app.answer(alone, holes).await }.boxed()))
    }
}

impl App {
    fn send(&self, alone: bool) -> &Command {
        let other = self.manifest.without_caller.as_ref().filter(|_| alone);
        other.map_or(&self.manifest.send, |o| &o.send)
    }

    async fn answer(&self, alone: bool, holes: Holes) -> Option<String> {
        let read = self.manifest.read.as_ref()?;
        let other = self.manifest.without_caller.as_ref().filter(|_| alone).and_then(|o| o.reply.as_ref());
        self.follow(read, other.or(read.reply.as_ref())?, holes).await
    }
}
