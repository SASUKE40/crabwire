//! ChatGPT dots (docs/spec/32-agents-companion.md section 21). A dot either reads a mailbox with crabwire's tools or
//! sits in Slack as a bot, where crabwire writes to it and picks up what it answers.

use super::{Block, Level, Manifest, Outgoing, routines};
use crate::{
    Error, Result,
    app::SharedApp,
    config::{self, BlockCfg},
    core::{access, chat, conversations, inbox, messaging, targets},
    types::*,
    util,
};
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

mod posting;
mod replies;
mod scan;
mod web;

#[cfg(test)]
mod tests;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS dot_sends (
    handle TEXT PRIMARY KEY, block TEXT NOT NULL, slack TEXT NOT NULL, space TEXT NOT NULL, dot TEXT NOT NULL,
    slug TEXT NOT NULL, name TEXT NOT NULL, channel TEXT NOT NULL, ts TEXT, mode TEXT NOT NULL, as_owner INTEGER NOT NULL,
    permalink TEXT, sent_at REAL NOT NULL, poll_until REAL NOT NULL, answered_at REAL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS dot_sends_by_channel ON dot_sends(space, channel, sent_at);
";

const KIND: &str = "dot";
const MAILBOX: &str = "chatgpt";
const LEVEL: &str = "L2";

// ---- Settings ----

/// How one dot is set up below `dots`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    key: String,
    user_id: Option<String>,
    slug: String,
    name: String,
    mailbox: Option<String>,
    disabled: bool,
    /// Set up through `connect` rather than in the config file.
    stored: bool,
}

#[derive(Debug, Clone)]
struct Settings {
    by_mailbox: bool,
    workspace: Option<String>,
    channel: String,
    create: bool,
    app_ids: Vec<String>,
    words: Vec<String>,
    rescan: Duration,
    poll: Duration,
    default: Option<String>,
    group_dm: bool,
    owner_dm: bool,
    agents_as_owner: bool,
    owner_posts: bool,
    entries: Vec<Entry>,
}

/// Reads settings and names the key that is wrong.
struct Reader<'a> {
    path: String,
    raw: &'a Value,
}

impl Reader<'_> {
    fn wrong(&self, key: &str, want: &str) -> Error {
        Error::invalid(format!("{}.{key} must be {want}", self.path))
    }
    fn text(&self, key: &str) -> Result<Option<String>> {
        match &self.raw[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
            _ => Err(self.wrong(key, "text")),
        }
    }
    fn flag(&self, key: &str, usual: bool) -> Result<bool> {
        match &self.raw[key] {
            Value::Null => Ok(usual),
            Value::Bool(b) => Ok(*b),
            _ => Err(self.wrong(key, "true or false")),
        }
    }
    fn list(&self, key: &str) -> Result<Option<Vec<String>>> {
        let list = match &self.raw[key] {
            Value::Null => return Ok(None),
            Value::String(s) => vec![Value::from(s.as_str())],
            Value::Array(list) => list.clone(),
            _ => return Err(self.wrong(key, "a list of texts")),
        };
        let text = |v: &Value| v.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let all: Option<Vec<String>> = list.iter().map(text).collect();
        all.map(Some).ok_or_else(|| self.wrong(key, "a list of texts"))
    }
    /// A pause in the given unit.
    fn pause(&self, key: &str, usual: f64, unit: f64) -> Result<Duration> {
        let n = match &self.raw[key] {
            Value::Null => usual,
            v => v.as_f64().filter(|n| *n > 0.0 && *n <= 86_400.0).ok_or_else(|| self.wrong(key, "above zero"))?,
        };
        Ok(Duration::from_secs_f64(n * unit))
    }
    fn one_of(&self, key: &str, usual: &str, other: &str) -> Result<bool> {
        match self.text(key)? {
            None => Ok(false),
            Some(v) if v == usual || v == other => Ok(v == other),
            Some(_) => Err(self.wrong(key, &format!("{usual} or {other}"))),
        }
    }
}

fn is_user_id(id: &str) -> bool {
    id.len() >= 3
        && matches!(id.as_bytes()[0], b'U' | b'W')
        && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn slug_of(text: &str) -> String {
    util::slugify(text).chars().take(40).collect::<String>().trim_end_matches('-').into()
}

impl Settings {
    /// `stored` holds the keys of dots that were added through `connect`.
    fn read(cfg: &BlockCfg, stored: &[String]) -> Result<Self> {
        let r = Reader { path: format!("blocks.{}", cfg.name), raw: &cfg.raw };
        let mut entries = match &cfg.raw["dots"] {
            Value::Null => vec![],
            Value::Object(rows) => {
                let known = |(key, raw): (&String, &Value)| Entry::read(&r.path, key, raw, stored.contains(key));
                rows.iter().map(known).collect::<Result<Vec<_>>>()?
            }
            _ => return Err(r.wrong("dots", "a mapping")),
        };
        entries.sort_by_key(|e| e.stored);
        Ok(Self {
            by_mailbox: r.one_of("delivery", "slack", "mailbox")?,
            workspace: r.text("workspace")?,
            channel: r.text("channel")?.unwrap_or_else(|| "#agents".into()),
            create: r.flag("create", true)?,
            app_ids: r.list("app_ids")?.unwrap_or_default(),
            words: r.list("match")?.unwrap_or_else(|| vec!["dot".into()]).iter().map(|w| w.to_lowercase()).collect(),
            rescan: r.pause("rescan_minutes", 30.0, 60.0)?,
            poll: r.pause("poll_seconds", 5.0, 1.0)?,
            default: r.text("default")?.map(|d| d.to_lowercase()),
            group_dm: r.flag("group_dm", false)?,
            owner_dm: r.flag("owner_dm", false)?,
            agents_as_owner: r.flag("agents_as_owner", false)?,
            owner_posts: r.one_of("owner_posts_as", "crabwire", "owner")?,
            entries,
        })
    }
}

impl Entry {
    fn read(path: &str, key: &str, raw: &Value, stored: bool) -> Result<Self> {
        let r = Reader { path: format!("{path}.dots.{key}"), raw };
        if !raw.is_object() && !raw.is_null() {
            return Err(Error::invalid(format!("{} must be a mapping", r.path)));
        }
        let user_id = r.text("user_id")?;
        if user_id.as_deref().is_some_and(|id| !is_user_id(id)) {
            return Err(r.wrong("user_id", "a Slack user id"));
        }
        let slug = slug_of(&r.text("slug")?.unwrap_or_else(|| key.into()));
        if slug.is_empty() {
            return Err(r.wrong("slug", "a name with a letter or digit"));
        }
        let mailbox = r.text("mailbox")?.map(|m| m.to_lowercase());
        if mailbox.as_deref().is_some_and(|m| !crate::core::agents::valid_name(m)) {
            return Err(r.wrong("mailbox", "the name of an agent"));
        }
        Ok(Self {
            key: key.into(),
            user_id,
            name: r.text("name")?.unwrap_or_else(|| key.into()),
            slug,
            mailbox,
            disabled: r.flag("disabled", false)?,
            stored,
        })
    }
}

// ---- Dots ----

/// A dot that messages can be sent to.
#[derive(Debug, Clone, PartialEq)]
struct Dot {
    /// Slack user id, config key, or slug of a stored dot.
    id: String,
    slug: String,
    name: String,
    icon: Option<String>,
    source: &'static str,
    /// None for a dot in Slack.
    mailbox: Option<String>,
}

impl Dot {
    fn answers_to(&self, name: &str) -> bool {
        self.id.eq_ignore_ascii_case(name) || self.slug.eq_ignore_ascii_case(name)
    }
}

pub struct Dots {
    cfg: BlockCfg,
    settings: Settings,
    /// Last look at the Slack workspace.
    seen: Mutex<Arc<scan::Scan>>,
    /// Answers are stored one at a time, so none counts twice.
    storing: tokio::sync::Mutex<()>,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let saved = config::stored_blocks(&app.store)?.into_iter().find(|(name, _)| *name == cfg.name);
    let saved: Value = saved.and_then(|(_, text)| serde_json::from_str(&text).ok()).unwrap_or_default();
    let stored: Vec<String> = saved["dots"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let settings = Settings::read(&cfg, &stored)?;
    let seen = Mutex::new(Arc::new(scan::Scan::saved(app, &cfg)?));
    let block = Arc::new(Dots { cfg, settings, seen, storing: tokio::sync::Mutex::default() });
    chat::register_consumer(app, &block.cfg.name, block.clone());
    Ok(block)
}

impl Dots {
    fn seen(&self) -> Arc<scan::Scan> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Every dot; the first one with a slug keeps it.
    fn dots(&self) -> Vec<Dot> {
        let s = &self.settings;
        let by_mailbox = |e: &&Entry| !e.disabled && (s.by_mailbox || (e.mailbox.is_some() && e.user_id.is_none()));
        let from_entry = |e: &Entry| Dot {
            id: if e.stored { e.slug.clone() } else { e.key.clone() },
            slug: e.slug.clone(),
            name: e.name.clone(),
            icon: None,
            source: if e.stored { "stored" } else { "config" },
            mailbox: Some(e.mailbox.clone().unwrap_or_else(|| MAILBOX.into())),
        };
        let mut all: Vec<Dot> = if s.by_mailbox { vec![] } else { self.discovered() };
        all.extend(s.entries.iter().filter(by_mailbox).map(from_entry));
        let mut out: Vec<Dot> = vec![];
        for dot in all {
            if !out.iter().any(|d| d.slug == dot.slug) {
                out.push(dot);
            }
        }
        out
    }

    fn discovered(&self) -> Vec<Dot> {
        let seen = self.seen();
        let dot = |found: &scan::Found| {
            let entry = self.settings.entries.iter().find(|e| e.user_id.as_ref() == Some(&found.user));
            if entry.is_some_and(|e| e.disabled) {
                return None;
            }
            let own = slug_of(&found.name);
            Some(Dot {
                id: found.user.clone(),
                slug: match entry {
                    Some(e) => e.slug.clone(),
                    None if own.is_empty() => found.user.to_lowercase(),
                    None => own,
                },
                name: entry.map_or_else(|| found.name.clone(), |e| e.name.clone()),
                icon: found.icon.clone(),
                source: "discovered",
                mailbox: None,
            })
        };
        seen.found.iter().filter_map(dot).collect()
    }

    /// The dot that `dot` means: the default, else the only one.
    fn main_dot(&self) -> Option<Dot> {
        let all = self.dots();
        match &self.settings.default {
            Some(name) => all.into_iter().find(|d| d.answers_to(name)),
            None if all.len() == 1 => all.into_iter().next(),
            None => None,
        }
    }

    fn find(&self, id: &str) -> Result<Dot> {
        let all = self.dots();
        if let Some(dot) = all.iter().find(|d| d.answers_to(id)) {
            return Ok(dot.clone());
        }
        if let Some(dot) = self.main_dot().filter(|_| id.eq_ignore_ascii_case(KIND)) {
            return Ok(dot);
        }
        let known: Vec<String> = all.iter().map(|d| d.slug.clone()).collect();
        Err(match (known.is_empty(), id.eq_ignore_ascii_case(KIND)) {
            (true, _) => Error::not_found("There are no dots yet. connect(what=\"dots\") sets one up."),
            (_, true) => Error::invalid(format!("Which dot? Use one of: {}.", known.join(", "))),
            _ => Error::not_found(format!("There is no such dot. Known dots: {}.", known.join(", "))),
        })
    }

    async fn to_mailbox(
        &self,
        app: &SharedApp,
        who: &Caller,
        dot: &Dot,
        mailbox: &str,
        out: &Outgoing,
    ) -> Result<Value> {
        let mail = routines::mail(app, who, mailbox, out, out.project.clone())?;
        let mut result = messaging::deliver_and_wake(app, who, mail).await?;
        result["dot"] = dot.slug.clone().into();
        result["mode"] = "mailbox".into();
        Ok(result)
    }
}

// ---- Sends in Slack ----

/// One message to a dot in Slack.
#[derive(Debug, Clone)]
struct Sent {
    handle: String,
    /// Slack block and workspace label.
    slack: String,
    space: String,
    dot: String,
    slug: String,
    name: String,
    channel: String,
    /// None until the owner approved the post and the dot answered in its thread.
    ts: Option<String>,
    mode: String,
    as_owner: bool,
    permalink: Option<String>,
    sent_at: f64,
}

const SENT: &str = "handle, slack, space, dot, slug, name, channel, ts, mode, as_owner, permalink, sent_at";

impl Sent {
    fn read(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            handle: r.get(0)?,
            slack: r.get(1)?,
            space: r.get(2)?,
            dot: r.get(3)?,
            slug: r.get(4)?,
            name: r.get(5)?,
            channel: r.get(6)?,
            ts: r.get(7)?,
            mode: r.get(8)?,
            as_owner: r.get(9)?,
            permalink: r.get(10)?,
            sent_at: r.get(11)?,
        })
    }

    fn save(&self, app: &SharedApp, block: &str, poll_until: f64) -> Result<()> {
        app.store.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO dot_sends (block, handle, slack, space, dot, slug, name, channel, ts, mode,
                     as_owner, permalink, sent_at, poll_until) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    block,
                    self.handle,
                    self.slack,
                    self.space,
                    self.dot,
                    self.slug,
                    self.name,
                    self.channel,
                    self.ts,
                    self.mode,
                    self.as_owner,
                    self.permalink,
                    self.sent_at,
                    poll_until
                ],
            )?;
            Ok(())
        })
    }
}

/// Messages of this block that fit, newest first.
fn sends(app: &SharedApp, block: &str, filter: &str, args: &[&(dyn rusqlite::ToSql + Sync)]) -> Result<Vec<Sent>> {
    let sql = format!("SELECT {SENT} FROM dot_sends WHERE block=?1 AND {filter} ORDER BY sent_at DESC");
    app.store.with(|c| {
        let mut q = c.prepare_cached(&sql)?;
        let mut all: Vec<&dyn rusqlite::ToSql> = vec![&block];
        all.extend(args.iter().map(|a| *a as &dyn rusqlite::ToSql));
        Ok(q.query_map(&all[..], Sent::read)?.collect::<rusqlite::Result<_>>()?)
    })
}

impl Dots {
    fn sent(&self, app: &SharedApp, handle: &str) -> Result<Option<Sent>> {
        Ok(sends(app, &self.cfg.name, "handle=?2", &[&handle])?.pop())
    }

    /// When a dot in Slack last answered.
    fn last_seen(&self, app: &SharedApp, dot: &str) -> Option<f64> {
        let sql = "SELECT max(answered_at) FROM dot_sends WHERE block=?1 AND dot=?2";
        let read = app.store.with(|c| {
            Ok(c.query_row(sql, [&self.cfg.name, dot], |r| r.get::<_, Option<f64>>(0)).optional()?.flatten())
        });
        read.ok().flatten()
    }

    fn answers(&self, app: &SharedApp, who: &Caller, handle: &str, tail: u32) -> Result<Value> {
        let sent = self.sent(app, handle)?;
        let found = conversations::get(app, handle)?.filter(|c| c.destination == self.cfg.name);
        let (Some(c), Some(sent)) = (found, sent) else { return Err(Error::not_found("Conversation not found.")) };
        let items = inbox::items_of(app, std::slice::from_ref(&c.handle), 0, 10_000)?;
        let replies: Vec<Value> = items
            .iter()
            .filter(|i| i["kind"] == "final")
            .map(|i| json!({"text": i["text"], "final": true, "from": i["from"]}))
            .collect();
        if !replies.is_empty() {
            access::saw_third_party(app, &who.agent);
        }
        let keep = if tail == 0 { 10 } else { tail as usize };
        Ok(json!({
            "conversation": c.handle, "status": c.status, "dot": sent.slug, "permalink": sent.permalink,
            "final": replies.last().map(|r| r["text"].clone()),
            "replies": replies[replies.len().saturating_sub(keep)..],
        }))
    }

    fn view(&self, app: &SharedApp, owner: bool) -> Value {
        let dots = self.dots();
        let (mut problems, mut next) = (vec![], None);
        let mut out =
            json!({"delivery": if self.settings.by_mailbox { "mailbox" } else { "slack" }, "dots": dots.len()});
        if !self.settings.by_mailbox {
            let seen = self.seen();
            problems.extend(seen.problem.clone());
            if let Some(line) = seen.invite() {
                problems.push(format!("someone is missing in the channel for dots; write there: {line}"));
                next = Some(line);
            }
            if owner {
                out["workspace"] = json!(web::Workspace::find(app, &self.settings).map(|w| w.label));
                out["channel"] = json!(seen.channel);
            }
        }
        if dots.is_empty() {
            next.get_or_insert_with(|| "connect(what=\"dots\")".into());
        }
        out["online"] = problems.is_empty().into();
        out["configured"] = (!dots.is_empty()).into();
        out["next_step"] = json!(next);
        out["problems"] = json!(problems);
        out
    }
}

// ---- Block ----

#[async_trait::async_trait]
impl Block for Dots {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "ChatGPT dots".into(),
            kind: "sink",
            level: Level { out: Some(LEVEL), in_: None },
            speaks: vec!["message", "result"],
            verbs: vec!["send", "result", "status"],
            targets: vec![json!({"kind": KIND, "slug_from": "name", "persona": true})],
            config_schema: json!({
                "delivery": "slack or mailbox", "workspace": "label of a Slack workspace",
                "channel": "relay channel in Slack, name or id", "create": "make the channel when it is missing",
                "app_ids": "Slack app ids of dots", "match": "words in the names of dots", "rescan_minutes": 30,
                "poll_seconds": 5, "default": "the dot that `dot` means",
                "dots": {"<name>": {"user_id": "", "slug": "", "name": "", "mailbox": MAILBOX, "disabled": false}},
                "group_dm": false, "owner_dm": false, "agents_as_owner": false, "owner_posts_as": "crabwire or owner",
            }),
            routable: true,
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if !self.settings.by_mailbox {
            tokio::spawn(scan::run(self.clone(), app.clone()));
        }
        // Earlier messages in Slack still get their answers in mailbox mode.
        tokio::spawn(replies::run(self, app));
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        self.view(app, owner)
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        let row = |d: Dot| Target {
            kind: KIND.into(),
            level: Some(LEVEL.into()),
            slugs: vec![d.slug.clone()],
            persona: Some(json!({"id": format!("dot-{}", d.slug), "name": d.name, "icon_url": d.icon})),
            avatar_url: d.icon.clone(),
            extra: Map::from_iter([
                ("source".to_string(), d.source.into()),
                ("created_by".into(), Value::Null),
                ("last_seen_at".into(), json!(self.last_seen(app, &d.id).map(util::iso))),
            ]),
            name: d.name,
            id: d.id,
            ..Default::default()
        };
        Ok(self.dots().into_iter().map(row).collect())
    }

    fn default_target(&self) -> Option<String> {
        self.main_dot().map(|d| format!("{KIND}:{}", d.id))
    }

    /// `dot` alone. With several dots it stays as it is, so that the error can name them.
    fn recognise(&self, text: &str) -> Option<(String, String)> {
        let is_alias = text.trim().eq_ignore_ascii_case(KIND) && !self.dots().is_empty();
        is_alias.then(|| (KIND.into(), self.main_dot().map_or_else(|| KIND.into(), |d| d.id)))
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        if out.kind != KIND {
            return Err(Error::not_found("Use the slug of a dot."));
        }
        let dot = self.find(&out.id)?;
        match &dot.mailbox {
            Some(mailbox) => self.to_mailbox(app, who, &dot, mailbox, &out).await,
            None => self.to_slack(app, who, &dot, out).await,
        }
    }

    async fn status(&self, app: &SharedApp, who: &Caller, conversation: &str, _: u32, _: bool) -> Result<Value> {
        self.answers(app, who, conversation, 0)
    }
    async fn result(&self, app: &SharedApp, who: &Caller, conversation: &str, tail: u32) -> Result<Value> {
        self.answers(app, who, conversation, tail)
    }
}

/// The dots changed, so the list of targets has to be read again.
fn changed(app: &SharedApp) {
    targets::invalidate(app);
    app.bus.emit(crate::bus::Event::Changed { topic: "tokens" });
}
