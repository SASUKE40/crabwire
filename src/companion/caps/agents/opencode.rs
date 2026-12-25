//! Sessions of an OpenCode server, through the HTTP API its own programs use.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::Env,
        rpc::{self, Sse},
        shared::{
            Busy, Prompt, Session, WAKE_TTL, Wake, already_waiting, blocked, list_action, listing, lock, native_key,
            not_running, prompt_action, session_events, unexpected, unreachable, valid_session,
        },
        unknown_action,
    },
    util,
};
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

const NAME: &str = "OpenCode";
const TIMEOUT: Duration = Duration::from_secs(10);
const BODY_LIMIT: usize = 16 << 20;
const POLL: Duration = Duration::from_secs(5);
const RELIST: Duration = Duration::from_secs(6 * 3600);
/// Directories asked separately for status and approvals: those of the latest sessions.
const DIRECTORIES: usize = 32;

/// One path of the server's API description.
#[derive(Debug, Clone)]
struct Route {
    path: String,
    /// The query parameter that selects a directory.
    directory: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Routes {
    new: bool,
    list: Route,
    events: Route,
    prompt: Route,
    /// Whether the text goes into `prompt.text` instead of `text`.
    nested: bool,
    messages: Route,
    /// `true` when it lists only active sessions.
    status: Option<(Route, bool)>,
    /// Pending approvals of one session, and of all.
    pending: Vec<Route>,
    all_pending: Vec<Route>,
    wait: Option<Route>,
}

/// The API description with its session parameter normalised to `{}`.
struct Paths<'a> {
    doc: &'a Value,
    by_name: HashMap<String, (&'a str, &'a Value)>,
}

impl<'a> Paths<'a> {
    fn new(doc: &'a Value) -> Self {
        let paths = doc["paths"].as_object().into_iter().flatten();
        let by_name = paths.map(|(path, item)| {
            let name = path.replace("{sessionID}", "{}").replace("{id}", "{}");
            (name, (path.as_str(), item))
        });
        Self { doc, by_name: by_name.collect() }
    }

    fn find(&self, method: &str, names: &[&str]) -> Option<Route> {
        names.iter().find_map(|name| {
            let (path, item) = self.by_name.get(*name)?;
            let operation = item.get(method)?;
            let parameters = [&operation["parameters"], &item["parameters"]];
            let mut parameters = parameters.into_iter().filter_map(Value::as_array).flatten();
            let directory = parameters.find_map(|p| match self.resolve(p)["name"].as_str()? {
                "directory" => Some("directory"),
                "location" | "location[directory]" => Some("location[directory]"),
                _ => None,
            });
            Some(Route { path: path.to_string(), directory })
        })
    }

    fn resolve(&self, value: &'a Value) -> &'a Value {
        let target = value["$ref"].as_str().and_then(|r| self.doc.pointer(r.strip_prefix('#')?));
        target.unwrap_or(value)
    }

    fn all(&self, names: &[&[&str]]) -> Vec<Route> {
        names.iter().filter_map(|n| self.find("get", n)).collect()
    }

    fn new_api(&self) -> Option<Routes> {
        let prompt = "/api/session/{}/prompt";
        let body = self.resolve(&self.by_name.get(prompt)?.1["post"]["requestBody"]);
        let properties = &self.resolve(&body["content"]["application/json"]["schema"])["properties"];
        let nested = !properties["text"].is_object();
        if nested && !properties["prompt"].is_object() {
            return None;
        }
        let status = self.find("get", &["/api/session/active"]).map(|r| (r, true));
        Some(Routes {
            new: true,
            list: self.find("get", &["/api/session"])?,
            events: self.find("get", &["/api/event"])?,
            prompt: self.find("post", &[prompt])?,
            nested,
            messages: self.find("get", &["/api/session/{}/message"])?,
            status: status.or_else(|| Some((self.find("get", &["/api/session/status"])?, false))),
            pending: self
                .all(&[&["/api/session/{}/permission"], &["/api/session/{}/form", "/api/session/{}/question"]]),
            all_pending: self.all(&[&["/api/permission/request"], &["/api/form", "/api/question/request"]]),
            wait: self.find("post", &["/api/session/{}/wait", "/api/experimental/session/{}/wait"]),
        })
    }

    fn legacy(&self) -> Option<Routes> {
        Some(Routes {
            new: false,
            // `/session` leaves out the sessions of other projects.
            list: self.find("get", &["/experimental/session", "/session"])?,
            // The global stream also carries the sessions of other folders.
            events: self.find("get", &["/global/event", "/event"])?,
            prompt: self.find("post", &["/session/{}/prompt_async"])?,
            nested: false,
            messages: self.find("get", &["/session/{}/message"])?,
            status: self.find("get", &["/session/status"]).map(|r| (r, false)),
            pending: vec![],
            all_pending: self.all(&[&["/permission"], &["/question"]]),
            wait: None,
        })
    }
}

struct Api {
    http: reqwest::Client,
    base: String,
    password: Option<String>,
    routes: Routes,
}

impl Api {
    async fn discover(env: &Env) -> Result<Self> {
        let url = server_url(env).ok_or_else(|| fail(BAD_URL))?;
        let http = rpc::pin_localhost(rpc::local_http()).build()?;
        let base = url.as_str().trim_end_matches('/').to_string();
        let password = env.get("OPENCODE_SERVER_PASSWORD").map(Into::into);
        let none = Route { path: String::new(), directory: None };
        let empty = Routes {
            new: false,
            list: none.clone(),
            events: none.clone(),
            prompt: none.clone(),
            nested: false,
            messages: none,
            status: None,
            pending: vec![],
            all_pending: vec![],
            wait: None,
        };
        let mut api = Self { http, base, password, routes: empty };
        for path in ["/doc", "/openapi.json"] {
            let Ok(doc) = api.json(api.request(Method::GET, path)).await else { continue };
            let paths = Paths::new(&doc);
            // Servers that offer both keep a separate history behind `/api`, which the user never sees.
            if let Some(routes) = paths.legacy().or_else(|| paths.new_api()) {
                api.routes = routes;
                return Ok(api);
            }
        }
        Err(fail("The OpenCode server does not answer or offers no supported API."))
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let request = self.http.request(method, format!("{}{path}", self.base));
        match &self.password {
            Some(password) => request.basic_auth("opencode", Some(password)),
            None => request,
        }
    }

    fn route(&self, method: Method, route: &Route, session: &str, directory: &str) -> reqwest::RequestBuilder {
        let path = route.path.replace("{sessionID}", session).replace("{id}", session);
        let request = self.request(method, &path);
        match route.directory {
            Some(name) if !directory.is_empty() => request.query(&[(name, directory)]),
            _ => request,
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        request.timeout(TIMEOUT).send().await.map_err(|_| unreachable(NAME))
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        rpc::json_body(NAME, self.send(request).await?, BODY_LIMIT).await
    }

    /// The rows of one page and the cursor of the next, which the older routes send as a header.
    async fn page(&self, request: reqwest::RequestBuilder) -> Result<(Vec<Value>, Option<String>)> {
        let response = self.send(request).await?;
        let header = response.headers().get("x-next-cursor").and_then(|v| v.to_str().ok()).map(String::from);
        let mut page = rpc::json_body(NAME, response, BODY_LIMIT).await?;
        let cursor = page["cursor"]["next"].as_str().map(Into::into).or(header);
        Ok((take_rows(&mut page).ok_or_else(|| unexpected(NAME))?, cursor))
    }

    async fn list(&self) -> Result<Vec<Value>> {
        let mut rows = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let mut request = self.route(Method::GET, &self.routes.list, "", "");
            if let Some(cursor) = &cursor {
                request = request.query(&[("cursor", cursor)]);
            }
            let (mut page, next) = self.page(request).await?;
            rows.append(&mut page);
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        Ok(rows)
    }

    /// Asks `route` once per directory, or once when it does not take one.
    async fn per_directory(&self, route: &Route, directories: &BTreeSet<String>) -> Result<Vec<Value>> {
        if route.directory.is_none() || directories.is_empty() {
            return Ok(vec![self.json(self.route(Method::GET, route, "", "")).await?]);
        }
        let ask = |d: &String| self.json(self.route(Method::GET, route, "", d));
        let answers = futures::future::join_all(directories.iter().map(ask)).await;
        answers.into_iter().collect()
    }

    /// Whether one session waits for the user.
    async fn is_blocked(&self, session: &str, directory: &str) -> Result<bool> {
        for route in &self.routes.pending {
            let mut page = self.json(self.route(Method::GET, route, session, directory)).await?;
            if take_rows(&mut page).is_none_or(|rows| !rows.is_empty()) {
                return Ok(true);
            }
        }
        if self.routes.pending.is_empty() {
            for route in &self.routes.all_pending {
                let mut page = self.json(self.route(Method::GET, route, "", directory)).await?;
                let rows = take_rows(&mut page).unwrap_or_default();
                if rows.iter().any(|r| r["sessionID"] == session) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Messages from the newest back to the one with id `from`, which is included; `None` when it is not found.
    async fn messages(&self, session: &str, directory: &str, from: &str) -> Result<Option<Vec<Message>>> {
        let mut out = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..6 {
            let mut request = self.route(Method::GET, &self.routes.messages, session, directory);
            request = match &cursor {
                Some(cursor) => {
                    request.query(&[("limit", "50"), (if self.routes.new { "cursor" } else { "before" }, cursor)])
                }
                None if self.routes.new => request.query(&[("limit", "50"), ("order", "desc")]),
                None => request.query(&[("limit", "50")]),
            };
            let (mut rows, next) = self.page(request).await?;
            cursor = next;
            if !self.routes.new {
                rows.reverse();
            }
            for row in &rows {
                let message = Message::new(row);
                let found = message.id == from;
                out.push(message);
                if found {
                    return Ok(Some(out));
                }
            }
            if cursor.is_none() {
                break;
            }
        }
        Ok(None)
    }
}

/// The rows of an answer, plain or under `data`.
fn take_rows(page: &mut Value) -> Option<Vec<Value>> {
    let rows = if page.is_array() { page } else { &mut page["data"] };
    match rows.take() {
        Value::Array(rows) => Some(rows),
        _ => None,
    }
}

#[derive(Default)]
struct Message {
    id: String,
    user: bool,
    assistant: bool,
    parent: Option<String>,
    text: String,
    finished: bool,
    failed: bool,
}

impl Message {
    /// Reads `{info, parts}` of the older API or a flat message of the new one.
    fn new(row: &Value) -> Self {
        let info = if row["info"].is_object() { &row["info"] } else { row };
        let role = info["role"].as_str().or(info["type"].as_str()).unwrap_or_default();
        let parts = [&row["parts"], &row["content"]].into_iter().find_map(Value::as_array);
        let hidden = |p: &Value| ["synthetic", "ignored", "summary"].iter().any(|k| p[*k] == true);
        let texts = parts.into_iter().flatten().filter(|p| p["type"] == "text" && !hidden(p));
        let texts: Vec<&str> = texts.filter_map(|p| p["text"].as_str()).filter(|t| !t.trim().is_empty()).collect();
        Self {
            id: info["id"].as_str().unwrap_or_default().into(),
            user: role == "user",
            assistant: role == "assistant" && !hidden(info),
            parent: info["parentID"].as_str().map(Into::into),
            text: texts.join("\n"),
            finished: !info["time"]["completed"].is_null() && info["finish"] != "tool-calls",
            failed: !info["error"].is_null(),
        }
    }
}

/// What the messages say about a prompt.
#[derive(Debug, PartialEq)]
enum Progress {
    Waiting,
    Done(String),
    Failed,
}

/// `messages` are newest first and end with the prompt. `idle` means that the server itself said it is done.
fn progress(messages: &[Message], idle: bool) -> Progress {
    let Some((prompt, later)) = messages.split_last() else { return Progress::Waiting };
    // Messages of the turn, oldest first: up to the next message of the user.
    let turn = later.iter().rev().take_while(|m| !m.user);
    let ours = |m: &&Message| m.assistant && m.parent.as_ref().is_none_or(|p| *p == prompt.id);
    let superseded = later.iter().any(|m| m.user);
    match turn.filter(ours).last() {
        None if superseded && idle => Progress::Failed,
        None => Progress::Waiting,
        Some(m) if m.failed => Progress::Failed,
        Some(m) if m.finished || idle || superseded => Progress::Done(m.text.clone()),
        Some(_) => Progress::Waiting,
    }
}

#[derive(Default, Clone)]
struct Known {
    name: String,
    directory: String,
    archived: bool,
    state: &'static str,
    /// Ids of pending approvals.
    pending: BTreeSet<String>,
}

impl Known {
    fn update(&mut self, info: &Value) {
        let directory = info["directory"].as_str().or(info["location"]["directory"].as_str());
        self.directory = directory.unwrap_or(&self.directory).into();
        self.name = info["title"].as_str().unwrap_or(&self.name).into();
        self.archived = !info["time"]["archived"].is_null();
    }
    fn session(&self, id: &str) -> Session {
        let state = if self.pending.is_empty() { self.state } else { "blocked" };
        Session::new("opencode", id, "opencode", state).name(&self.name).dir(&self.directory)
    }
}

fn status_word(status: &Value) -> &'static str {
    match status["type"].as_str().or(status.as_str()) {
        Some("busy" | "running" | "retry") => "working",
        Some("idle") => "idle",
        _ => "unknown",
    }
}

struct Turn {
    message: String,
    directory: String,
    wake: Arc<Wake>,
}

pub struct OpenCode {
    env: Env,
    shared: Arc<Shared>,
    api: tokio::sync::Mutex<Option<Arc<Api>>>,
    known: Mutex<BTreeMap<String, Known>>,
    turns: Mutex<HashMap<String, Turn>>,
    busy: Mutex<BTreeSet<String>>,
    last_id: Mutex<u64>,
    changed: Arc<Notify>,
}

const BAD_URL: &str = "Set CRABWIRE_OPENCODE_URL to the address of an OpenCode server on this computer.";

fn server_url(env: &Env) -> Option<url::Url> {
    let raw = env.get("CRABWIRE_OPENCODE_URL")?;
    rpc::loopback_url(raw, &["http", "https"]).filter(|u| u.query().is_none())
}

impl OpenCode {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self {
            env,
            shared,
            api: Default::default(),
            known: Mutex::default(),
            turns: Mutex::default(),
            busy: Mutex::default(),
            last_id: Mutex::new(0),
            changed: Arc::default(),
        }
    }

    async fn api(&self) -> Result<Arc<Api>> {
        let mut slot = self.api.lock().await;
        if let Some(api) = &*slot {
            return Ok(api.clone());
        }
        let api = Arc::new(Api::discover(&self.env).await?);
        *slot = Some(api.clone());
        Ok(api)
    }

    /// `msg_`, the low 48 bits of milliseconds times 4096 made strictly increasing, and 14 random digits. OpenCode
    /// compares ids as text, so the width has to be its own.
    fn message_id(&self) -> String {
        let now = ((util::now() * 1000.0) as u64) << 12;
        let mut last = self.last_id.lock().unwrap();
        *last = now.max(*last + 1);
        format!("msg_{:012x}{}", *last & 0xffff_ffff_ffff, hex::encode(util::random_bytes::<7>()))
    }

    /// Reads everything again and returns the visible sessions.
    async fn refresh(&self, api: &Api) -> Result<Vec<Session>> {
        let mut known: BTreeMap<String, Known> = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for row in api.list().await? {
            if let Some(id) = row["id"].as_str().filter(|id| valid_session(id)) {
                let mut item = Known { state: "unknown", ..Default::default() };
                item.update(&row);
                if directories.len() < DIRECTORIES && !item.archived && !item.directory.is_empty() {
                    directories.insert(item.directory.clone());
                }
                known.insert(id.into(), item);
            }
        }
        if let Some((route, active)) = &api.routes.status {
            let pages = api.per_directory(route, &directories).await?;
            // A session missing from the answer for its directory is idle.
            let asked = |k: &Known| *active || route.directory.is_some() && directories.contains(&k.directory);
            known.values_mut().filter(|k| asked(k)).for_each(|k| k.state = "idle");
            for page in pages {
                let states = if page["data"].is_object() { &page["data"] } else { &page };
                for (id, status) in states.as_object().into_iter().flatten() {
                    if let Some(item) = known.get_mut(id) {
                        item.state = if *active { "working" } else { status_word(status) };
                    }
                }
            }
        }
        for route in &api.routes.all_pending {
            for mut page in api.per_directory(route, &directories).await? {
                for row in take_rows(&mut page).unwrap_or_default() {
                    if let Some(item) = row["sessionID"].as_str().and_then(|id| known.get_mut(id)) {
                        item.pending.insert(row["id"].as_str().unwrap_or_default().into());
                    }
                }
            }
        }
        known.retain(|_, k| !k.archived);
        let sessions = known.iter().map(|(id, k)| k.session(id)).collect();
        *lock(&self.known) = known;
        Ok(sessions)
    }

    async fn watch(&self, ctx: &Ctx) -> Result<()> {
        let api = self.api().await?;
        let request = api.route(Method::GET, &api.routes.events, "", "").header("accept", "text/event-stream");
        let opened = tokio::time::timeout(TIMEOUT, request.send()).await;
        let stream = opened.map_err(|_| unreachable(NAME))?.map_err(|_| unreachable(NAME))?;
        if !stream.status().is_success() {
            return Err(unreachable(NAME));
        }
        let mut events = Sse::new(stream);
        let polls = api.routes.status.as_ref().is_some_and(|s| s.1);
        let mut next = Instant::now();
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(next) => {
                    let sessions = self.refresh(&api).await?;
                    self.shared.sync(ctx, "opencode", &sessions).await;
                    self.shared.healthy("opencode");
                    next = Instant::now() + if polls { POLL } else { RELIST };
                    self.check_turns(ctx, &api).await;
                }
                () = self.changed.notified() => self.check_turns(ctx, &api).await,
                event = events.next() => {
                    let event = event?.ok_or_else(|| unreachable(NAME))?;
                    if self.event(ctx, &api, &event).await {
                        next = next.min(Instant::now() + Duration::from_secs(1));
                    }
                }
            }
        }
    }

    /// Applies one event; true asks for a new list.
    async fn event(&self, ctx: &Ctx, api: &Api, event: &Value) -> bool {
        let event = if event["payload"].is_object() { &event["payload"] } else { event };
        let body = if event["data"].is_object() { &event["data"] } else { &event["properties"] };
        let kind = event["type"].as_str().unwrap_or_default().replace(".v2.", ".");
        let id = [&body["sessionID"], &body["info"]["id"]].into_iter().find_map(Value::as_str).unwrap_or_default();
        let (group, verb) = kind.split_once('.').unwrap_or_default();
        let mut finished = None;
        let session = {
            let mut known = lock(&self.known);
            if group == "session"
                && ["created", "updated", "moved", "deleted", "archived", "unarchived"].contains(&verb)
            {
                let Some(item) = known.get_mut(id).filter(|_| verb == "updated" && body["info"].is_object()) else {
                    return true;
                };
                item.update(&body["info"]);
                if item.archived {
                    return true;
                }
            }
            let Some(item) = known.get_mut(id) else { return group == "session" && !id.is_empty() };
            let request = [&body["id"], &body["requestID"], &body["formID"]].into_iter().find_map(Value::as_str);
            let request = request.unwrap_or_default();
            match (group, verb) {
                ("permission" | "question" | "form", "asked" | "created") => {
                    item.pending.insert(request.into());
                }
                ("permission" | "question" | "form", "replied" | "rejected" | "cancelled") => {
                    // The id of the request, not of the event, names what is settled.
                    let settled = body["requestID"].as_str().unwrap_or(request);
                    item.pending.remove(settled);
                }
                ("session", "status") => {
                    item.state = status_word(&body["status"]);
                    finished = (item.state == "idle").then_some(true);
                }
                ("session", "idle" | "execution.succeeded") => {
                    item.state = "idle";
                    finished = Some(true);
                }
                ("session", "execution.failed" | "execution.interrupted") => {
                    item.state = "idle";
                    finished = Some(false);
                }
                ("session", "execution.started" | "next.step.started") => item.state = "working",
                ("session", "updated") => {}
                _ => return false,
            }
            item.session(id)
        };
        self.shared.report(ctx, "opencode", &session).await;
        match finished {
            Some(true) => self.check(ctx, api, id, true).await,
            Some(false) => self.failed(api, id).await,
            None => {}
        }
        false
    }

    async fn check_turns(&self, ctx: &Ctx, api: &Api) {
        let ids: Vec<String> = lock(&self.turns).keys().cloned().collect();
        for id in ids {
            let working = lock(&self.known).get(&id).is_some_and(|k| k.state == "working");
            if !working {
                self.check(ctx, api, &id, false).await;
            }
        }
    }

    async fn turn_messages(&self, api: &Api, session: &str) -> Option<(Arc<Wake>, Vec<Message>)> {
        let (message, directory, wake) = {
            let mut turns = lock(&self.turns);
            let turn = turns.get(session)?;
            if !self.shared.alive(&turn.wake) {
                turns.remove(session);
                return None;
            }
            (turn.message.clone(), turn.directory.clone(), turn.wake.clone())
        };
        Some((wake, api.messages(session, &directory, &message).await.ok()??))
    }

    async fn check(&self, ctx: &Ctx, api: &Api, session: &str, idle: bool) {
        let Some((wake, messages)) = self.turn_messages(api, session).await else { return };
        match progress(&messages, idle) {
            Progress::Waiting => return,
            Progress::Done(text) => self.shared.answer(ctx, &wake, &text),
            Progress::Failed => self.shared.consume(&wake),
        }
        lock(&self.turns).remove(session);
    }

    /// The run failed or was stopped: our prompt is lost if it was already part of it.
    async fn failed(&self, api: &Api, session: &str) {
        if let Some((wake, _)) = self.turn_messages(api, session).await {
            self.shared.consume(&wake);
            lock(&self.turns).remove(session);
        }
    }

    async fn prompt(&self, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &[])?;
        let id = prompt.session.as_str();
        if !valid_session(id) {
            return Err(not_running());
        }
        let _busy = Busy::claim(&self.busy, id)?;
        let key = native_key("opencode", id);
        if self.shared.wake(&key).is_some() {
            return Err(already_waiting());
        }
        let api = self.api().await?;
        let mut known = Known::default();
        let row = api.list().await?.into_iter().find(|r| r["id"] == id).ok_or_else(not_running)?;
        known.update(&row);
        if known.archived {
            return Err(not_running());
        }
        if api.is_blocked(id, &known.directory).await? {
            return Err(blocked());
        }
        let message = self.message_id();
        let body = match (api.routes.new, api.routes.nested) {
            (false, _) => json!({"messageID": message, "parts": [{"type": "text", "text": prompt.text}]}),
            (_, false) => json!({"id": message, "delivery": "queue", "text": prompt.text}),
            (_, true) => json!({"id": message, "delivery": "queue", "prompt": {"text": prompt.text}}),
        };
        let request = api.route(Method::POST, &api.routes.prompt, id, &known.directory).json(&body);
        let response = api.send(request).await?;
        if api.routes.new {
            if rpc::json_body(NAME, response, BODY_LIMIT).await?["data"]["id"] != *message {
                return Err(unexpected(NAME));
            }
        } else if response.status().as_u16() != 204 {
            return Err(fail("OpenCode refused the message."));
        }
        let wake = self.shared.register("opencode", vec![key], &prompt);
        let directory = known.directory.clone();
        self.wait(&api, id, &directory, wake.clone());
        lock(&self.turns).insert(id.into(), Turn { message, directory, wake });
        self.changed.notify_one();
        Ok(json!({"queued": true}))
    }

    /// Lets the server say when the session is done, besides the events.
    fn wait(&self, api: &Arc<Api>, session: &str, directory: &str, wake: Arc<Wake>) {
        let Some(route) = &api.routes.wait else { return };
        let request = api.route(Method::POST, route, session, directory).timeout(WAKE_TTL);
        let (changed, shared) = (self.changed.clone(), self.shared.clone());
        tokio::spawn(async move {
            if request.send().await.is_ok_and(|r| r.status().is_success()) && shared.alive(&wake) {
                changed.notify_one();
            }
        });
    }
}

#[async_trait::async_trait]
impl Capability for OpenCode {
    fn name(&self) -> &'static str {
        "opencode"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        if server_url(&self.env).is_none() {
            return Some(BAD_URL.into());
        }
        self.api().await.err().map(|e| e.message)
    }

    async fn manifest(&self, ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        let about = "See and message OpenCode sessions.";
        let usable = self.unavailable(ctx).await.is_none();
        usable.then(|| manifest("1", NAME, about, actions, &session_events("opencode")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("opencode");
        let once = || async {
            let result = self.watch(&ctx).await;
            // The server may have been replaced by another version.
            *self.api.lock().await = None;
            result
        };
        self.shared.watch("opencode", true, once).await;
        Ok(())
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                let api = self.api().await?;
                Ok(listing(&self.refresh(&api).await?))
            }
            "prompt" => self.prompt(&args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("opencode")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, prompt, serve_http, until};
    use axum::{
        Json, Router,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
    };
    use tokio::sync::broadcast;

    struct World {
        new: bool,
        /// Offers the routes of both APIs.
        both: bool,
        messages: Vec<Value>,
        prompts: Vec<Value>,
        pending: Vec<Value>,
        active: Vec<&'static str>,
        directories: Vec<String>,
        events: broadcast::Sender<Value>,
    }
    type Shared = Arc<Mutex<World>>;

    fn doc(new: bool) -> Value {
        let directory = json!([{"name": "directory", "in": "query"}]);
        if !new {
            return json!({"paths": {
                "/session": {"get": {}}, "/event": {"get": {}},
                "/session/{sessionID}/prompt_async": {"post": {"parameters": directory}},
                "/session/{sessionID}/message": {"get": {"parameters": directory}},
                "/session/status": {"get": {"parameters": directory}}, "/permission": {"get": {"parameters": directory}},
            }});
        }
        json!({
            "paths": {
                "/api/session": {"get": {}}, "/api/event": {"get": {}}, "/api/session/{id}/message": {"get": {}},
                "/api/session/active": {"get": {}}, "/api/session/{id}/permission": {"get": {}},
                "/api/permission/request": {"get": {}},
                "/api/session/{id}/prompt": {"post": {"requestBody": {"content": {"application/json": {
                    "schema": {"$ref": "#/components/schemas/P"}}}}}},
            },
            "components": {"schemas": {"P": {"properties": {"prompt": {"type": "object"}}}}},
        })
    }

    async fn answer(
        State(world): State<Shared>,
        headers: HeaderMap,
        method: axum::http::Method,
        Path(path): Path<String>,
        Query(query): Query<HashMap<String, String>>,
        body: Option<Json<Value>>,
    ) -> Response {
        assert!(headers["authorization"].to_str().unwrap().starts_with("Basic "));
        let mut w = world.lock().unwrap();
        w.directories.extend(query.get("directory").cloned());
        let row = |id: &str, archived: Value| json!({"id": id, "title": "fix", "directory": "/a/repo", "time": {"archived": archived}});
        let value = match path.as_str() {
            "openapi.json" if w.both => {
                let (mut both, new) = (doc(false), doc(true));
                both["components"] = new["components"].clone();
                both["paths"]["/experimental/session"] = json!({"get": {}});
                both["paths"].as_object_mut().unwrap().extend(new["paths"].as_object().unwrap().clone());
                both
            }
            "openapi.json" => doc(w.new),
            "experimental/session" if query.contains_key("cursor") => json!([row("ses_2", Value::Null)]),
            "experimental/session" => {
                return ([("x-next-cursor", "7")], Json(json!([row("ses_1", Value::Null)]))).into_response();
            }
            "session" => json!([row("ses_1", Value::Null), row("ses_old", json!(5))]),
            "api/session" => {
                json!({"data": [{"id": "ses_1", "title": "fix", "location": {"directory": "/a/repo"}, "time": {}}]})
            }
            "api/session/active" => {
                let active: serde_json::Map<_, _> = w.active.iter().map(|a| (a.to_string(), json!({}))).collect();
                json!({"data": active})
            }
            "session/status" => json!({"ses_1": {"type": "busy"}}),
            "permission" => json!(w.pending),
            "api/permission/request" | "api/session/ses_1/permission" => json!({"data": w.pending}),
            "session/ses_1/message" => json!(w.messages),
            "api/session/ses_1/message" => {
                assert_eq!(query["order"], "desc");
                json!({"data": w.messages.iter().rev().collect::<Vec<_>>(), "cursor": {}})
            }
            "session/ses_1/prompt_async" | "api/session/ses_1/prompt" => {
                assert_eq!(method, "POST");
                let body = body.unwrap().0;
                w.prompts.push(body.clone());
                if !w.new {
                    return StatusCode::NO_CONTENT.into_response();
                }
                json!({"data": {"id": body["id"]}})
            }
            "event" | "api/event" => {
                let events = w.events.subscribe();
                let stream = futures::stream::unfold(events, |mut events| async move {
                    let event = events.recv().await.ok()?;
                    Some((Ok::<_, std::io::Error>(format!("data: {event}\n\n")), events))
                });
                return axum::body::Body::from_stream(stream).into_response();
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        Json(value).into_response()
    }

    struct Fake {
        bed: Bed,
        cap: Arc<OpenCode>,
        ctx: Ctx,
        world: Shared,
    }

    impl Fake {
        async fn new(new: bool, both: bool) -> Self {
            let world = Arc::new(Mutex::new(World {
                new,
                both,
                messages: vec![],
                prompts: vec![],
                pending: vec![],
                active: vec![],
                directories: vec![],
                events: broadcast::channel(64).0,
            }));
            let app = Router::new().route("/{*path}", axum::routing::any(answer)).with_state(world.clone());
            let url = format!("http://localhost:{}", serve_http(app).await);
            let bed = Bed::new();
            let env = bed.env(&[("CRABWIRE_OPENCODE_URL", &url), ("OPENCODE_SERVER_PASSWORD", "pw")]);
            let cap = Arc::new(OpenCode::new(env, bed.shared.clone()));
            let ctx = bed.ctx(Value::Null);
            assert!(cap.manifest(&ctx).await.is_some());
            let (running, context) = (cap.clone(), ctx.clone());
            tokio::spawn(async move { running.run(context).await });
            bed.host.wait("opencode.session", 1).await;
            Self { bed, cap, ctx, world }
        }
        async fn send(&self) -> Result<String> {
            let reply = self.cap.invoke(&self.ctx, "prompt", prompt("ses_1", "opencode", "do")).await?;
            assert_eq!(reply, json!({"queued": true}));
            let sent = self.world.lock().unwrap().prompts.last().cloned().unwrap();
            Ok(sent["id"].as_str().or(sent["messageID"].as_str()).unwrap().into())
        }
        fn tell(&self, event: Value) {
            self.world.lock().unwrap().events.send(event).unwrap();
        }
    }

    #[tokio::test]
    async fn the_older_api() {
        let f = Fake::new(false, false).await;
        let reports = f.bed.host.of("opencode.session");
        assert_eq!(reports.len(), 1, "archived sessions are left out");
        assert_eq!((&reports[0]["state"], &reports[0]["dir"]), (&json!("working"), &json!("repo")));
        let id = f.send().await.unwrap();
        assert_eq!(f.world.lock().unwrap().prompts[0]["parts"], json!([{"type": "text", "text": "do"}]));
        assert!(f.world.lock().unwrap().directories.iter().all(|d| d == "/a/repo"));
        let assistant = |id: &str, parent: &str, parts: Value| json!({"info": {"id": id, "role": "assistant", "parentID": parent, "time": {"completed": 1}}, "parts": parts});
        let user = |id: &str| json!({"info": {"id": id, "role": "user"}, "parts": []});
        f.world.lock().unwrap().messages = vec![
            assistant("m0", "x", json!([{"type": "text", "text": "old"}])),
            user(&id),
            assistant(
                "m1",
                &id,
                json!([{"type": "text", "text": "a"}, {"type": "tool"}, {"type": "text", "text": " "},
                {"type": "text", "text": "hidden", "synthetic": true}, {"type": "text", "text": "b"}]),
            ),
            user("later"),
            assistant("m2", "later", json!([{"type": "text", "text": "not ours"}])),
        ];
        f.tell(json!({"payload": {"type": "session.idle", "properties": {"sessionID": "ses_1"}}}));
        assert_eq!(f.bed.host.wait("opencode.reply", 1).await[0]["text"], "a\nb");
        assert_eq!(f.bed.host.of("opencode.session").last().unwrap()["state"], "idle");
    }

    #[tokio::test]
    async fn the_older_routes_are_preferred() {
        let f = Fake::new(false, true).await;
        let reports = f.bed.host.wait("opencode.session", 2).await;
        let states: Vec<_> = reports.iter().map(|r| (r["session"].as_str(), r["state"].as_str())).collect();
        assert_eq!(states, [(Some("ses_1"), Some("working")), (Some("ses_2"), Some("idle"))]);
        f.send().await.unwrap();
        assert!(f.world.lock().unwrap().prompts[0]["messageID"].is_string());
    }

    #[tokio::test]
    async fn the_new_api() {
        let f = Fake::new(true, false).await;
        assert_eq!(f.bed.host.of("opencode.session")[0]["state"], "idle");
        f.tell(json!({"type": "permission.v2.asked", "data": {"sessionID": "ses_1", "id": "p1"}}));
        assert_eq!(f.bed.host.wait("opencode.session", 2).await[1]["state"], "blocked");
        f.tell(json!({"type": "permission.v2.replied", "data": {"sessionID": "ses_1", "requestID": "p1"}}));
        assert_eq!(f.bed.host.wait("opencode.session", 3).await[2]["state"], "idle");
        f.world.lock().unwrap().pending = vec![json!({"id": "p2", "sessionID": "ses_1"})];
        assert!(f.send().await.is_err(), "an approval appeared");
        f.world.lock().unwrap().pending.clear();
        let id = f.send().await.unwrap();
        let sent = f.world.lock().unwrap().prompts[0].clone();
        assert_eq!((&sent["delivery"], &sent["prompt"]), (&json!("queue"), &json!({"text": "do"})));
        assert!(f.send().await.is_err(), "one wake per session");
        f.tell(json!({"type": "session.execution.succeeded", "data": {"sessionID": "ses_1"}}));
        f.world.lock().unwrap().messages = vec![
            json!({"id": id, "type": "user", "text": "do"}),
            json!({"id": "a", "type": "assistant", "content": [{"type": "text", "text": "yes"}], "time": {}}),
        ];
        f.tell(json!({"type": "session.execution.started", "data": {"sessionID": "ses_1"}}));
        f.tell(json!({"type": "session.execution.succeeded", "data": {"sessionID": "ses_1"}}));
        assert_eq!(f.bed.host.wait("opencode.reply", 1).await[0]["text"], "yes");
        until(|| f.bed.shared.wake("native:opencode:ses_1").is_none()).await;
        let id = f.send().await.unwrap();
        f.world.lock().unwrap().messages = vec![json!({"id": id, "type": "user", "text": "do"})];
        f.tell(json!({"type": "session.execution.failed", "data": {"sessionID": "ses_1"}}));
        until(|| f.bed.shared.wake("native:opencode:ses_1").is_none()).await;
        assert_eq!(f.bed.host.of("opencode.reply").len(), 1);
    }

    #[test]
    fn progress_of_a_prompt() {
        let user = |id: &str| Message { id: id.into(), user: true, ..Default::default() };
        let reply =
            |text: &str, finished| Message { assistant: true, text: text.into(), finished, ..Default::default() };
        assert_eq!(progress(&[user("p")], true), Progress::Waiting);
        assert_eq!(progress(&[reply("a", false), user("p")], false), Progress::Waiting);
        assert_eq!(progress(&[reply("a", true), user("p")], false), Progress::Done("a".into()));
        assert_eq!(progress(&[reply("b", true), user("q"), user("p")], true), Progress::Failed);
        assert_eq!(progress(&[user("q"), reply("a", false), user("p")], false), Progress::Done("a".into()));
        let failed = Message { assistant: true, failed: true, ..Default::default() };
        assert_eq!(progress(&[failed, user("p")], true), Progress::Failed);
    }

    #[test]
    fn message_ids_increase() {
        let bed = Bed::new();
        let cap = OpenCode::new(bed.env(&[]), bed.shared.clone());
        let ids: Vec<String> = (0..50).map(|_| cap.message_id()).collect();
        assert!(ids.windows(2).all(|w| w[0][..ids[0].len() - 14] < w[1][..ids[0].len() - 14]));
        // OpenCode's own: 12 digits of time, then 14 others.
        assert_eq!(ids[0].len(), "msg_".len() + 12 + 14);
        let time = u64::from_str_radix(&ids[0][4..16], 16).unwrap();
        let now = (((util::now() * 1000.0) as u64) << 12) & 0xffff_ffff_ffff;
        assert!(now.abs_diff(time) < 60_000 << 12, "{time:x} {now:x}");
        let url = |u: &str| server_url(&bed.env(&[("CRABWIRE_OPENCODE_URL", u)])).is_some();
        assert!(url("http://127.0.0.1:4096") && !url("http://127.0.0.1:4096/?a=1") && !url("http://10.0.0.1/"));
    }
}
