//! Inbox, conversations, sending, pauses and Slack requests (section 4).

use super::{Answer, Body, Failure, Params, digits, local_url, routing};
use crate::{
    Result,
    app::SharedApp,
    blocks::slack,
    core::{
        agents,
        conversations::{self, Conversation},
        inbox, messaging, projects, targets,
    },
    http::login::Owner,
    text,
    types::Target,
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

type App = State<SharedApp>;

const TITLE_CHARS: usize = 120;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/inbox", get(list))
        .route("/api/inbox/count", get(count))
        .route("/api/inbox/actions", post(act))
        .route("/api/inbox/pauses/{root}/resume", post(resume))
        .route("/api/conversations/{handle}", get(conversation))
        .route("/api/conversations/{handle}/messages", post(write))
        .route("/api/send", post(send))
        .route("/api/slack/requests/{rid}/{verb}", post(decide))
}

// ---- Rows ----

/// Known targets by address, for names and pictures.
pub(super) struct Names(HashMap<String, Target>);

impl Names {
    pub(super) async fn load(app: &SharedApp) -> Result<Self> {
        let rows = targets::all(app, false).await?.0;
        Ok(Self(rows.into_iter().map(|t| (t.address.clone(), t)).collect()))
    }
    pub(super) fn get(&self, address: &str) -> Option<&Target> {
        self.0.get(address)
    }
    /// By address, else by slug.
    pub(super) fn find(&self, text: &str) -> Option<&Target> {
        self.0.get(text).or_else(|| self.0.values().find(|t| t.slugs.iter().any(|s| s == text)))
    }
}

/// Members of `from` that a sender object can have besides `kind` and `name`.
const SENDER: &[&str] = &[
    "label",
    "agent",
    "auth",
    "origin",
    "trust",
    "workspace",
    "channel",
    "channel_name",
    "user",
    "user_name",
    "thread_id",
    "thread_ts",
    "ts",
    "message_id",
    "author",
    "title",
    "dot",
    "block",
    "space",
    "repo",
    "topic",
    "topic_name",
    "root",
    "message",
    "avatar_url",
];

/// A text, number or boolean; anything with structure stays out.
fn scalar(value: &Value) -> Option<&Value> {
    let filled = value.as_str().map_or(value.is_number() || value.is_boolean(), |s| !s.is_empty());
    filled.then_some(value)
}

fn sender(app: &SharedApp, from: &Value, names: &Names) -> Value {
    let text = |key: &str| from[key].as_str().filter(|s| !s.is_empty());
    let name = ["name", "label", "user_name", "agent", "author", "user", "id", "block"].iter().find_map(|k| text(k));
    let mut out = json!({"kind": text("kind").unwrap_or("system"), "name": name.unwrap_or("Crabwire")});
    for key in SENDER {
        if let Some(value) = from.get(key).and_then(scalar) {
            out[*key] = value.clone();
        }
    }
    let picture = match text("agent") {
        Some(agent) => names.get(&format!("agent:{agent}")).and_then(|t| t.avatar_url.as_deref()),
        None => text("avatar_url"),
    };
    if let Some(url) = local_url(app, picture) {
        out["avatar_url"] = url.into();
    }
    out
}

/// What a conversation row is made of.
struct Thread {
    root: Conversation,
    handles: Vec<String>,
    /// The first item, or null.
    first: Value,
}

impl Thread {
    fn load(app: &SharedApp, root: Conversation) -> Result<Self> {
        let mut handles = vec![];
        for handle in conversations::linked(app, &root.handle)? {
            if !conversations::is_archived(app, &handle)? {
                handles.push(handle);
            }
        }
        let first = inbox::items_of(app, &handles, 0, 1)?.pop().unwrap_or_default();
        Ok(Self { root, handles, first })
    }

    fn from(&self) -> &Value {
        if self.first["from"].is_object() { &self.first["from"] } else { &self.root.from }
    }

    fn row(&self, app: &SharedApp, names: &Names) -> Result<Value> {
        let (c, first, from) = (&self.root, &self.first, self.from());
        let address = c.target.clone().unwrap_or_default();
        let target = names.get(&address);
        let mut unread = false;
        for handle in &self.handles {
            unread = unread || inbox::is_unread(app, handle)?;
        }
        let kind_of = |block: &str| app.block(block).map_or(block.to_string(), |b| b.cfg().kind.clone());
        let sending = c.ref_.as_deref().filter(|_| c.is_mailbox()).unwrap_or(&c.owner);
        let mut row = json!({
            "handle": c.handle, "owner": sending, "destination": c.destination, "ref": c.ref_, "target": c.target,
            "open": c.open, "status": c.status, "project": c.project, "kind": first["kind"], "title": self.title(),
            "created_at": util::iso(c.created_at), "updated_at": util::iso(c.updated_at),
            "first_sender": sender(app, from, names), "first_target": target_name(app, target, &address),
            "target_kind": target.map_or_else(|| address_kind(&address), |t| Some(t.kind.as_str())),
            "destination_kind": kind_of(&c.destination), "unread": unread,
        });
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                row[key] = value;
            }
        };
        let place = |key: &str| [&c.origin[key], &from[key]].into_iter().find_map(scalar).cloned();
        let block = c.origin["block"].as_str().or(from["block"].as_str()).filter(|b| app.block(b).is_ok());
        put("target_avatar_url", local_url(app, target.and_then(|t| t.avatar_url.as_deref())).map(Value::from));
        put("source_block", block.map(Value::from));
        put("source_kind", block.map(|b| kind_of(b).into()));
        put("space", place("space").or_else(|| place("workspace")));
        put("channel", place("channel").or_else(|| place("repo")));
        put("channel_label", place("channel_name").or_else(|| place("repo")));
        put("for_owner", first.get("for_owner").cloned());
        put("resolved_by", first.get("resolved_by").cloned());
        // The server's own words, which nobody has to answer.
        put("notice", (from["kind"] == "system").then(|| true.into()));
        Ok(row)
    }

    /// Never empty: the subject, else the start of the text, else a general title.
    fn title(&self) -> String {
        let text = |v: &Value| v.as_str().map(|t| one_line(text::unframe(t))).filter(|t| !t.is_empty());
        let subject = text(&self.first["subject"]).or_else(|| text(&json!(self.root.title)));
        subject.or_else(|| text(&self.first["text"])).unwrap_or_else(|| "Conversation".into())
    }
}

fn one_line(text: &str) -> String {
    util::clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), TITLE_CHARS)
}

fn address_kind(address: &str) -> Option<&str> {
    match address.split_once(':')? {
        ("agent", _) => Some("agent"),
        (_, rest) => rest.split(':').next(),
    }
}

/// Display name of an address, known or not.
pub(super) fn target_name(app: &SharedApp, target: Option<&Target>, address: &str) -> Option<String> {
    if let Some(target) = target {
        return Some(target.name.clone());
    }
    match address.strip_prefix("agent:") {
        Some(agent) => Some(agents::label(app, agent)),
        None => address.splitn(3, ':').last().filter(|s| !s.is_empty()).map(str::to_string),
    }
}

/// True for messages to the owner itself, which are not the console's to show.
fn is_owners_own(c: &Conversation) -> bool {
    c.is_mailbox() && c.owner == "owner"
}

// ---- Inbox ----

struct Filters {
    project: Option<String>,
    sender: Option<String>,
    recipient: Option<String>,
    channel: Option<String>,
    block: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    q: Option<String>,
    unread: Option<bool>,
}

impl Filters {
    fn read(p: &Params) -> Result<Self, Failure> {
        let short = |name: &str| Ok::<_, Failure>(p.short(name, 200)?.map(str::to_string));
        let lower = |name: &str, max| Ok::<_, Failure>(p.short(name, max)?.map(str::to_lowercase));
        let project = p.text("project").map(str::to_string);
        if project.as_deref().is_some_and(|p| !projects::valid_slug(p)) {
            return Err(Failure::param("project"));
        }
        let unread = p.flag("unread")?;
        Ok(Self {
            project,
            sender: lower("sender", 200)?,
            recipient: lower("recipient", 200)?,
            channel: lower("channel", 200)?,
            block: short("block")?,
            kind: short("kind")?,
            status: short("status")?,
            q: lower("q", 500)?,
            unread: p.text("unread").map(|_| unread),
        })
    }

    /// What can be told from the record alone.
    fn fits_record(&self, c: &Conversation) -> bool {
        !is_owners_own(c)
            && self.project.as_ref().is_none_or(|p| c.project.as_ref() == Some(p))
            && self.status.as_ref().is_none_or(|s| c.status == *s)
    }

    fn fits(&self, app: &SharedApp, thread: &Thread, row: &Value) -> Result<bool> {
        let any = |wanted: &Option<String>, places: &[&Value]| {
            // The dashboard shows `grok-bot` as "Grok Bot".
            let has = |w: &String| {
                let name = w.replace(' ', "-");
                let mut texts = places.iter().filter_map(|v| v.as_str()).map(str::to_lowercase);
                texts.any(|s| s.contains(w) || s.contains(&name))
            };
            wanted.as_ref().is_none_or(has)
        };
        let from = &row["first_sender"];
        let who = ["name", "label", "agent", "user", "user_name"].map(|k| &from[k]);
        let blocks = [&row["destination"], &row["source_block"], &row["source_kind"], &row["destination_kind"]];
        let shown = self.kind.as_ref().is_none_or(|k| row["kind"].as_str().unwrap_or("conversation") == k)
            && self.block.as_ref().is_none_or(|b| blocks.iter().any(|v| *v == b.as_str()))
            && self.unread.is_none_or(|u| row["unread"] == u)
            && any(&self.sender, &[&who[..], &[&row["owner"]]].concat())
            && any(&self.recipient, &[&row["first_target"], &row["target"]])
            && any(&self.channel, &[&row["channel"], &row["channel_label"]]);
        let Some(q) = self.q.as_ref().filter(|_| shown) else { return Ok(shown) };
        if row["handle"] == q.as_str() || any(&self.q, &[&row["title"], &from["name"]]) {
            return Ok(true);
        }
        let mut after = 0;
        loop {
            let items = inbox::items_of(app, &thread.handles, after, 200)?;
            if items.iter().any(|i| any(&self.q, &[&i["text"], &i["subject"]])) {
                return Ok(true);
            }
            match items.last().and_then(|i| i["cursor"].as_i64()) {
                Some(last) if items.len() == 200 => after = last,
                _ => return Ok(false),
            }
        }
    }
}

/// Position in the list: time and handle of the last row of a page.
fn position(cursor: &str) -> Option<(f64, String)> {
    let (time, handle) = cursor.split_once(':')?;
    let (whole, part) = time.split_once('.').unwrap_or((time, "0"));
    let plain = digits(whole).is_some() && !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let time = time.parse::<f64>().ok().filter(|t| plain && t.is_finite())?;
    conversations::valid_handle(handle).then(|| (time, handle.to_string()))
}

async fn list(State(app): App, params: Params) -> Answer {
    let filters = Filters::read(&params)?;
    let limit = params.int("limit", 20, 1..=100)? as usize;
    let oldest = match params.text("sort") {
        None | Some("newest") => false,
        Some("oldest") => true,
        Some(_) => return Err(Failure::param("sort")),
    };
    let after = params.text("cursor").map(|c| position(c).ok_or_else(|| Failure::param("cursor"))).transpose()?;

    let mut roots = conversations::roots(&app)?;
    if oldest {
        roots.reverse();
    }
    if let Some((time, handle)) = &after {
        roots.retain(|c| {
            let order = c.updated_at.total_cmp(time).then_with(|| c.handle.cmp(handle));
            if oldest { order.is_gt() } else { order.is_lt() }
        });
    }
    let names = Names::load(&app).await?;
    let (mut rows, mut last, mut next) = (vec![], String::new(), None);
    for root in roots.into_iter().filter(|c| filters.fits_record(c)) {
        let here = format!("{}:{}", root.updated_at, root.handle);
        let thread = Thread::load(&app, root)?;
        let row = thread.row(&app, &names)?;
        if !filters.fits(&app, &thread, &row)? {
            continue;
        }
        if rows.len() == limit {
            next = Some(last);
            break;
        }
        rows.push(row);
        last = here;
    }
    let first_page = after.is_none();
    let (pauses, writes) = match first_page {
        true => (messaging::pauses(&app)?, slack::pending_writes(&app)?),
        false => (vec![], vec![]),
    };
    Ok(Json(json!({
        "conversations": rows, "next_cursor": next, "turn_cap": messaging::turn_cap(&app), "pauses": pauses,
        "pending_writes": writes,
    })))
}

/// For the menu: unread conversations, and what waits for a decision of the owner.
async fn count(State(app): App) -> Answer {
    let waiting = messaging::pauses(&app)?.len() + slack::pending_writes(&app)?.len();
    Ok(Json(json!({"unread": inbox::unread_threads(&app)?, "waiting": waiting})))
}

// ---- One conversation ----

const ITEM: &[&str] = &[
    "cursor",
    "handle",
    "kind",
    "at",
    "text",
    "status",
    "final",
    "in_reply_to",
    "trust",
    "project",
    "target",
    "target_kind",
    "event_id",
    "slack_kind",
    "count",
];

fn item(app: &SharedApp, item: &Value, names: &Names) -> Value {
    let mut out = Map::new();
    for key in ITEM {
        if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
            out.insert((*key).into(), value.clone());
        }
    }
    // Who wrote it is shown beside the text, so the frame for agents is left out.
    if let Some(text) = item["text"].as_str() {
        out.insert("text".into(), text::unframe(text).into());
    }
    if item["from"].is_object() {
        out.insert("from".into(), sender(app, &item["from"], names));
    }
    out.into()
}

/// The first message of the thread that a handle belongs to.
fn root_of(app: &SharedApp, owner: &Owner, handle: &str) -> Result<Conversation, Failure> {
    let missing = || Failure::new(404, "conversation not found");
    let who = owner.caller();
    let open = |handle: &str| match conversations::readable(app, &who, handle) {
        Ok(c) => Ok(c),
        Err(e) if e.status == 404 => Err(missing()),
        Err(e) => Err(e.into()),
    };
    let given = open(handle)?;
    let root = if given.root() == given.handle { given } else { open(given.root())? };
    if is_owners_own(&root) { Err(missing()) } else { Ok(root) }
}

async fn conversation(State(app): App, owner: Owner, Path(handle): Path<String>, params: Params) -> Answer {
    let after = params.int("cursor", 0, 0..=i64::MAX)?;
    let limit = params.int("limit", 100, 1..=200)?;
    let root = root_of(&app, &owner, &handle)?;
    let partners: Vec<Value> = messaging::partners(&app, &root)?
        .iter()
        .map(|agent| json!({"agent": agent, "name": agents::label(&app, agent)}))
        .collect();
    let names = Names::load(&app).await?;
    let thread = Thread::load(&app, root)?;
    let items = inbox::items_of(&app, &thread.handles, after, limit as u32)?;
    let cursor = items.last().and_then(|i| i["cursor"].as_i64()).unwrap_or(after);
    let items: Vec<Value> = items.iter().map(|i| item(&app, i, &names)).collect();
    Ok(Json(json!({"conversation": thread.row(&app, &names)?, "items": items, "cursor": cursor, "partners": partners})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    text: String,
    to: Option<String>,
}

/// The owner writes to an agent of the thread.
async fn write(State(app): App, owner: Owner, Path(handle): Path<String>, Body(w): Body<Write>) -> Answer {
    if w.text.trim().is_empty() {
        return Err(Failure::invalid());
    }
    let root = root_of(&app, &owner, &handle)?;
    let sent = messaging::write(&app, &owner.caller(), &root, w.to.as_deref(), &w.text).await;
    let sent = sent.map_err(Failure::refused("send_refused"))?;
    let applies = |key: &&&str| sent.get(**key).is_some_and(|v| !v.is_null());
    Ok(Json(SENT.iter().filter(applies).map(|k| (k.to_string(), sent[*k].clone())).collect()))
}

// ---- Sending ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    task: String,
    to: Option<String>,
    project: Option<String>,
    title: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

const SENT: &[&str] = &[
    "dry_run",
    "to",
    "block",
    "project",
    "route",
    "mode",
    "status",
    "handle",
    "conversation",
    "thread_id",
    "delivered",
    "mailbox",
    "fired",
    "routine",
    "note",
    "wake_target",
    "outcome",
    "reason",
    "already_fired",
    "woken_without_text",
];

async fn send(State(app): App, owner: Owner, Body(s): Body<Send>) -> Answer {
    if s.task.trim().is_empty() {
        return Err(Failure::invalid());
    }
    let (who, refused) = (owner.caller(), Failure::refused("send_refused"));
    let input = json!({"task": s.task, "to": s.to, "project": s.project, "title": s.title});
    let mut plan = messaging::preview(&app, &who, input.clone()).await.map_err(&refused)?;
    routing::check_captain(&app, plan["to"].as_str().unwrap_or_default()).await.map_err(&refused)?;
    let sent = if s.dry_run {
        plan["dry_run"] = true.into();
        plan
    } else {
        messaging::send(&app, &who, input).await.map_err(&refused)?
    };
    let applies = |key: &&&str| sent.get(**key).is_some_and(|v| !v.is_null());
    Ok(Json(SENT.iter().filter(applies).map(|k| (k.to_string(), sent[*k].clone())).collect()))
}

// ---- Actions ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    action: String,
    handles: Vec<String>,
    cursor: Option<i64>,
    count: Option<u64>,
}

async fn act(State(app): App, Body(a): Body<Act>) -> Answer {
    let mut handles: Vec<String> = vec![];
    for handle in &a.handles {
        if !handles.contains(handle) {
            handles.push(handle.clone());
        }
    }
    let valid = a.action == "read"
        && (1..=50).contains(&a.handles.len())
        && handles.iter().all(|h| (1..=256).contains(&h.chars().count()))
        && match a.cursor {
            Some(cursor) => cursor >= 1 && handles.len() == 1,
            None => a.count.is_none(),
        };
    if !valid {
        return Err(Failure::invalid());
    }
    let mut updated = vec![];
    for handle in handles {
        let known = conversations::get(&app, &handle)?.is_some_and(|c| !is_owners_own(&c));
        if !known || conversations::is_archived(&app, &handle)? {
            continue;
        }
        // The answers belong to it.
        let mut moved = false;
        for part in conversations::linked(&app, &handle)? {
            moved |= inbox::mark_read(&app, &part, a.cursor, a.count)?;
        }
        if moved {
            updated.push(handle);
        }
    }
    Ok(Json(json!({"updated": updated})))
}

async fn resume(State(app): App, owner: Owner, Path(root): Path<String>) -> Answer {
    let who = owner.caller();
    if !messaging::resume(&app, &who, &root)? {
        return Err(Failure::new(404, "pause_not_found"));
    }
    Ok(Json(json!({"root": root, "resumed": true})))
}

// ---- Slack writes that wait for the owner ----

async fn decide(State(app): App, owner: Owner, Path((rid, verb)): Path<(String, String)>) -> Answer {
    let missing = || Failure::new(404, "not_found");
    let approve = match verb.as_str() {
        "approve" => true,
        "reject" => false,
        _ => return Err(missing()),
    };
    match slack::decide(&app, &owner.caller(), &rid, approve).await {
        Ok(done) => Ok(Json(json!({"id": rid, "status": done["status"]}))),
        Err(e) if e.status == 404 => Err(missing()),
        Err(e) => Err(e.into()),
    }
}
