//! Readable copies of every note in the owner's Notion or Google Drive: one page or file per note, grouped by scope.
//! One way only: what changes there never comes back.

mod drive;
mod notion;
mod signin;
#[cfg(test)]
mod tests;

pub use signin::{Client, Flow, begin, finish};

use super::{
    archive,
    entry::{Entry, get_state, set_state},
    mirror::Job,
    place::Scope,
    write::done,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, audit, claims, notices, projects},
    types::*,
    util,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const RETRY_SECONDS: [f64; 4] = [60.0, 300.0, 900.0, 3600.0];
/// Name of the page or folder that holds everything.
const ROOT: &str = "crabwire";
const ARCHIVE: &str = "crabwire-memory.zip";
/// How often a request is repeated when the service asks to slow down.
const PATIENCE: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Notion,
    Drive,
}

impl Service {
    pub const ALL: [Self; 2] = [Self::Notion, Self::Drive];

    pub fn parse(id: &str) -> Result<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id).ok_or_else(|| Error::not_found("no such service"))
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Notion => "notion",
            Self::Drive => "drive",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Notion => "Notion",
            Self::Drive => "Google Drive",
        }
    }

    fn notice(self) -> String {
        format!("memory-cloud-{}", self.id())
    }

    fn place(self) -> String {
        format!("cloud:{}", self.id())
    }
}

/// What the owner's sign-in left behind, and what lies where.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Also tells one connection from the next. Absent while not connected.
    connected_at: Option<f64>,
    root: Option<Made>,
    /// By slot: `@<scope>` is the page or folder of a scope, `<scope>/<id>` a note.
    parts: BTreeMap<String, Part>,
    last_success_at: Option<f64>,
    last_error: Option<String>,
    next_retry_at: Option<f64>,
    failures: usize,
    /// Newest revision that is copied completely.
    rev: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Part {
    id: String,
    hash: String,
}

/// Something new at the service.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Made {
    id: String,
    url: Option<String>,
}

#[derive(Debug)]
enum Fail {
    /// The page or folder is not there any more.
    Gone,
    /// The sign-in no longer counts.
    SignIn,
    /// Only this one thing was refused.
    Refused(String),
    /// Nothing further can work now.
    Broken(String),
    /// The owner disconnected the service meanwhile.
    Stopped,
}

type Step<T> = std::result::Result<T, Fail>;

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        tracing::error!("memory copy: {e}");
        Self::Broken("The copy could not be written down here. The server log has the details.".into())
    }
}

fn load(c: &Connection, service: Service) -> Result<State> {
    Ok(get_state(c, &service.place())?.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

fn update(app: &SharedApp, service: Service, f: impl FnOnce(&mut State)) -> Result<State> {
    app.store.tx(|tx| {
        let mut state = load(tx, service)?;
        f(&mut state);
        set_state(tx, &service.place(), &serde_json::to_string(&state)?)?;
        Ok(state)
    })
}

fn newest(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT coalesce(max(rev), 0) FROM memory_history", [], |r| r.get(0))?)
}

// ---- For the owner ----

/// `base` is the address of this instance that the owner uses.
pub fn status(app: &SharedApp, who: &Caller, base: Option<&str>) -> Result<Value> {
    access::require_owner(who)?;
    let row = |service: Service| -> Result<Value> {
        let state = app.store.with(|c| load(c, service))?;
        Ok(json!({
            "service": service.id(), "connected": state.connected_at.is_some(),
            "ready": service != Service::Drive || signin::drive_client(app).is_some(),
            "busy": app.memory.cloud[service as usize].try_lock().is_err(),
            "url": state.root.and_then(|r| r.url),
            "notes": state.parts.keys().filter(|slot| !slot.starts_with('@')).count(),
            "last_success_at": state.last_success_at.map(util::iso), "last_error": state.last_error,
        }))
    };
    Ok(json!({
        "services": Service::ALL.into_iter().map(row).collect::<Result<Vec<_>>>()?,
        "redirect_uri": base.map(signin::redirect_uri),
    }))
}

/// Starts a copy that goes on after the answer.
pub fn copy_now(app: &SharedApp, who: &Caller, service: Service) -> Result<()> {
    access::require_owner(who)?;
    if app.store.with(|c| load(c, service))?.connected_at.is_none() {
        return Err(Error::invalid(format!("{} is not connected", service.label())));
    }
    let app = app.clone();
    tokio::spawn(async move { run(&app, service).await });
    Ok(())
}

/// Forgets the sign-in. What was copied stays where it is.
pub fn disconnect(app: &SharedApp, who: &Caller, service: Service) -> Result<()> {
    access::require_owner(who)?;
    update(app, service, |s| *s = State::default())?;
    claims::delete_secret(app, &signin::secret_name(service))?;
    notices::clear(app, &service.notice());
    done(app, who, "memory_cloud_disconnect", service.label());
    Ok(())
}

// ---- Copying ----

/// One attempt, with its result kept for the status and the next retry. True when everything is copied.
async fn run(app: &SharedApp, service: Service) -> bool {
    let _turn = app.memory.cloud[service as usize].lock().await;
    let result = copy(app, service).await;
    let text = match result {
        Ok(()) => {
            notices::clear(app, &service.notice());
            app.bus.emit(crate::bus::Event::Changed { topic: "inbox" });
            return true;
        }
        Err(Fail::Stopped) => return false,
        Err(Fail::SignIn) => format!("{} asks for a new sign-in. Connect it again.", service.label()),
        Err(Fail::Gone) => format!("{} does not keep the new page. Try again later.", service.label()),
        Err(Fail::Refused(text) | Fail::Broken(text)) => text,
    };
    let now = util::now();
    let kept = update(app, service, |s| {
        if s.connected_at.is_some() {
            s.last_error = Some(text.clone());
            s.next_retry_at = Some(now + RETRY_SECONDS[s.failures.min(RETRY_SECONDS.len() - 1)]);
            s.failures += 1;
        }
    });
    if kept.is_ok_and(|s| s.connected_at.is_some()) {
        notices::raise(app, &service.notice(), &format!("The memory copy failed. {text}"), json!({}));
        let entry = audit::Entry::by(&Caller::system("memory"), "memory", "memory_cloud_failed");
        audit::record(app, entry.target(service.label()).outcome("failed", text));
    }
    false
}

/// What the two services have in common.
enum Link {
    Notion(notion::Link),
    Drive(drive::Link),
}

impl Link {
    async fn open(app: &SharedApp, service: Service) -> Step<Self> {
        Ok(match service {
            Service::Notion => Self::Notion(notion::Link::open(app).await?),
            Service::Drive => Self::Drive(drive::Link::new(app)),
        })
    }

    /// Whether the place for everything is still in use. `fresh` is the first copy after a sign-in, which may be to
    /// another account.
    async fn alive(&mut self, root: &str, fresh: bool) -> Step<bool> {
        match self {
            Self::Notion(link) if fresh => match link.rename(root, ROOT).await {
                Ok(()) => Ok(true),
                Err(Fail::Gone) => Ok(false),
                Err(e) => Err(e),
            },
            Self::Notion(_) => Ok(true),
            Self::Drive(link) => link.alive(root).await,
        }
    }

    async fn folder(&mut self, parent: Option<&str>, name: &str) -> Step<Made> {
        match self {
            Self::Notion(link) => link.create(parent, name, "").await,
            Self::Drive(link) => link.folder(parent, name).await,
        }
    }

    async fn rename(&mut self, id: &str, name: &str) -> Step<()> {
        match self {
            Self::Notion(link) => link.rename(id, name).await,
            Self::Drive(link) => link.rename(id, name).await,
        }
    }

    async fn create(&mut self, parent: &str, e: &Entry) -> Step<Made> {
        match self {
            Self::Notion(link) => link.create(Some(parent), &e.title, &e.body).await,
            Self::Drive(link) => link.create(parent, &drive::File::note(e)).await,
        }
    }

    async fn replace(&mut self, id: &str, e: &Entry) -> Step<()> {
        match self {
            Self::Notion(link) => link.replace(id, &e.title, &e.body).await,
            Self::Drive(link) => link.replace(id, &drive::File::note(e)).await,
        }
    }

    async fn remove(&mut self, id: &str) -> Step<()> {
        match self {
            Self::Notion(link) => link.replace(id, "Removed", "Removed in crabwire.").await,
            Self::Drive(link) => link.remove(id).await,
        }
    }
}

struct Run<'a> {
    app: &'a SharedApp,
    service: Service,
    link: Link,
    state: State,
}

async fn copy(app: &SharedApp, service: Service) -> Step<()> {
    let state = app.store.with(|c| load(c, service))?;
    if state.connected_at.is_none() {
        return Err(Fail::Stopped);
    }
    let link = Link::open(app, service).await?;
    let mut run = Run { app, service, link, state };
    if let Some(root) = run.state.root.clone()
        && !run.link.alive(&root.id, run.state.last_success_at.is_none()).await?
    {
        run.start_over()?;
    }
    match run.pass().await {
        // Somebody threw the whole place away. One fresh start is enough.
        Err(Fail::Gone) => {
            run.start_over()?;
            run.pass().await
        }
        other => other,
    }
}

impl Run<'_> {
    /// Keeps a change at once, so that an interrupted copy goes on where it stopped.
    fn keep(&mut self, f: impl FnOnce(&mut State)) -> Step<()> {
        let since = self.state.connected_at;
        let mut same = false;
        let state = update(self.app, self.service, |s| {
            same = s.connected_at == since;
            if same {
                f(s);
            }
        })?;
        self.state = state;
        if same { Ok(()) } else { Err(Fail::Stopped) }
    }

    fn start_over(&mut self) -> Step<()> {
        self.keep(|s| (s.root, s.parts) = (None, BTreeMap::new()))
    }

    fn put(&mut self, slot: &str, id: String, hash: String) -> Step<()> {
        self.keep(|s| {
            s.parts.insert(slot.into(), Part { id, hash });
        })
    }

    async fn pass(&mut self) -> Step<()> {
        let rev = self.app.store.with(newest)?;
        let entries = archive::live(self.app)?;
        let root = match self.state.root.clone() {
            Some(root) => root.id,
            None => {
                let made = self.link.folder(None, ROOT).await?;
                let id = made.id.clone();
                self.keep(|s| s.root = Some(made))?;
                id
            }
        };
        let (mut refused, mut first) = (0, String::new());
        let mut wanted = BTreeSet::new();
        for e in &entries {
            let slot = format!("{}/{}", e.scope, e.id);
            match self.note(&root, &slot, e).await {
                Err(Fail::Refused(text)) => {
                    refused += 1;
                    if first.is_empty() {
                        first = text;
                    }
                }
                other => other?,
            }
            wanted.insert(slot);
        }
        let old: Vec<(String, String)> =
            self.state.parts.iter().map(|(slot, p)| (slot.clone(), p.id.clone())).collect();
        for (slot, id) in old {
            if slot.starts_with('@') || wanted.contains(&slot) {
                continue;
            }
            match self.link.remove(&id).await {
                Ok(()) | Err(Fail::Gone) => {}
                Err(e) => return Err(e),
            }
            self.keep(|s| {
                s.parts.remove(&slot);
            })?;
        }
        self.archive(&root, rev).await?;
        if refused > 0 {
            let notes = if refused == 1 { "1 note".into() } else { format!("{refused} notes") };
            return Err(Fail::Refused(format!("{} refused {notes}: {first}", self.service.label())));
        }
        self.keep(|s| {
            (s.rev, s.failures, s.last_error, s.next_retry_at) = (rev, 0, None, None);
            s.last_success_at = Some(util::now());
        })
    }

    async fn note(&mut self, root: &str, slot: &str, e: &Entry) -> Step<()> {
        let hash = util::sha256_hex(json!([e.title, e.body, e.tags, e.namespace, e.key]).to_string());
        let group = self.group(root, &e.scope).await?;
        if let Some(part) = self.state.parts.get(slot).cloned() {
            if part.hash == hash {
                return Ok(());
            }
            match self.link.replace(&part.id, e).await {
                Ok(()) => return self.put(slot, part.id, hash),
                Err(Fail::Gone) => {}
                Err(e) => return Err(e),
            }
        }
        let made = match self.link.create(&group, e).await {
            // Somebody threw the page of this scope away, with all notes in it.
            Err(Fail::Gone) => {
                let (own, inside) = (format!("@{}", e.scope), format!("{}/", e.scope));
                self.keep(|s| s.parts.retain(|slot, _| *slot != own && !slot.starts_with(&inside)))?;
                let group = self.group(root, &e.scope).await?;
                self.link.create(&group, e).await?
            }
            other => other?,
        };
        self.put(slot, made.id, hash)
    }

    /// The page or folder of a scope.
    async fn group(&mut self, root: &str, scope: &str) -> Step<String> {
        let name = match Scope::parse(scope)? {
            Scope::General => "General".into(),
            Scope::Agent(name) => name,
            Scope::Project(slug) => projects::name(self.app, &slug).unwrap_or(slug),
        };
        let (slot, hash) = (format!("@{scope}"), util::sha256_hex(&name));
        let id = match self.state.parts.get(&slot).cloned() {
            Some(part) if part.hash == hash => return Ok(part.id),
            Some(part) => match self.link.rename(&part.id, &name).await {
                Ok(()) => part.id,
                Err(Fail::Gone) => self.link.folder(Some(root), &name).await?.id,
                Err(e) => return Err(e),
            },
            None => self.link.folder(Some(root), &name).await?.id,
        };
        self.put(&slot, id.clone(), hash)?;
        Ok(id)
    }

    /// Google Drive also gets the archive, which this instance or another one can read again.
    async fn archive(&mut self, root: &str, rev: i64) -> Step<()> {
        let Link::Drive(link) = &mut self.link else { return Ok(()) };
        let (slot, hash) = ("@@archive", rev.to_string());
        let old = self.state.parts.get(slot).cloned();
        if old.as_ref().is_some_and(|part| part.hash == hash) {
            return Ok(());
        }
        let (bytes, _) = archive::pack(self.app)?;
        let file = drive::File { name: ARCHIVE.into(), kind: "application/zip", bytes };
        let kept = match &old {
            Some(part) => match link.replace(&part.id, &file).await {
                Ok(()) => Some(part.id.clone()),
                Err(Fail::Gone) => None,
                Err(e) => return Err(e),
            },
            None => None,
        };
        let id = match kept {
            Some(id) => id,
            None => link.create(root, &file).await?.id,
        };
        self.put(slot, id, hash)
    }
}

/// Copies some time after a change.
pub struct Cloud(pub Service);

impl Job for Cloud {
    fn delays(&self, app: &SharedApp) -> (Duration, Duration) {
        let seconds = |key: &str, default| app.cfg.f64(key, default).clamp(0.0, 86_400.0);
        (
            Duration::from_secs_f64(seconds("memory.backup.debounce_s", 30.0)),
            Duration::from_secs_f64(seconds("memory.backup.max_delay_s", 300.0)),
        )
    }

    async fn run(&self, app: SharedApp) -> Option<Duration> {
        let wait = |at: f64| Duration::from_secs_f64((at - util::now()).clamp(1.0, 3600.0));
        let state = app.store.with(|c| load(c, self.0)).ok()?;
        let rev = app.store.with(newest).ok()?;
        if state.connected_at.is_none() || (state.failures == 0 && state.rev == rev) {
            return None;
        }
        if let Some(at) = state.next_retry_at.filter(|at| *at > util::now()) {
            return Some(wait(at));
        }
        if run(&app, self.0).await {
            return None;
        }
        app.store.with(|c| load(c, self.0)).ok()?.next_retry_at.map(wait)
    }
}

// ---- Talking to a service ----

/// Sends what `make` builds, with a token that still counts. Waits when the service asks for it.
async fn send(
    app: &SharedApp,
    service: Service,
    make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
) -> Step<reqwest::Response> {
    let mut token = signin::token(app, service, false).await?;
    let (mut renewed, mut waits) = (false, 0);
    loop {
        let request = make(&app.net.api).bearer_auth(&token);
        let response = request
            .send()
            .await
            .map_err(|_| Fail::Broken(format!("{} could not be reached. Check the connection.", service.label())))?;
        match response.status().as_u16() {
            401 if !renewed => {
                renewed = true;
                token = signin::token(app, service, true).await?;
            }
            401 => return Err(Fail::SignIn),
            429 | 503 if waits < PATIENCE => {
                waits += 1;
                let asked = response.headers().get("retry-after").and_then(|v| v.to_str().ok()?.trim().parse().ok());
                tokio::time::sleep(Duration::from_secs(asked.unwrap_or(2u64).clamp(1, 30))).await;
            }
            429 | 500.. => {
                return Err(Fail::Broken(format!(
                    "{} is busy and answered with status {}.",
                    service.label(),
                    response.status().as_u16()
                )));
            }
            _ => return Ok(response),
        }
    }
}

/// The address of a service. Tests put their own server in its place.
fn address(app: &SharedApp, host: &str, path: &str) -> String {
    #[cfg(test)]
    if let Some(fake) = app.memory.fake_cloud.lock().unwrap().as_deref() {
        return format!("{fake}{path}");
    }
    let _ = app;
    format!("https://{host}{path}")
}
