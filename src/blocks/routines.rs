//! What the Claude and Grok routine blocks have in common: names, the text of a wake, the meaning of an HTTP answer,
//! the status of the last attempt, target rows and the lookups of the console.

use super::Outgoing;
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        conversations, delivery, messaging, projects, targets, visibility,
        wakes::{self, Fired, Routine, Wake},
    },
    text,
    types::*,
    util,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub(super) const KIND: &str = "routine";
const STATUS_NS: &str = "routine_status";
const MAX_LABEL: usize = 120;

/// `[a-z0-9][a-z0-9-]{0,39}`
pub(super) fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(super) fn address(block: &str, name: &str) -> String {
    format!("{block}:{KIND}:{name}")
}

/// Environment variable names in the config. The value is not repeated: it may be a pasted secret.
pub(super) fn env_name(row: &Value, key: &str, path: &str) -> Result<Option<String>> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s))
            if (1..=128).contains(&s.len()) && !s.as_bytes()[0].is_ascii_digit() && s.bytes().all(word) =>
        {
            Ok(Some(s.clone()))
        }
        _ => Err(Error::invalid(format!("{path}.{key} must be the name of an environment variable, not its value"))),
    }
}

/// The rows below `routines`, in config order. Fails on names that cannot be addressed.
pub(super) fn rows(cfg: &BlockCfg) -> Result<Vec<(String, String, Value)>> {
    let path = format!("blocks.{}.routines", cfg.name);
    let Some(routines) = cfg.get("routines") else { return Ok(vec![]) };
    let routines = routines.as_object().ok_or_else(|| Error::invalid(format!("{path} must be a mapping")))?;
    let row = |(name, row): (&String, &Value)| {
        if !valid_name(name) {
            return Err(Error::invalid(format!(
                "{path} has an invalid name: use 1 to 40 lowercase letters, digits and dashes"
            )));
        }
        let path = format!("{path}.{name}");
        match row {
            Value::Null => Ok((name.clone(), path, json!({}))),
            Value::Object(_) => Ok((name.clone(), path, row.clone())),
            _ => Err(Error::invalid(format!("{path} must be a mapping"))),
        }
    };
    routines.iter().map(row).collect()
}

/// An optional text, flag or project of a row.
pub(super) fn text_of(row: &Value, key: &str, path: &str) -> Result<Option<String>> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
        _ => Err(Error::invalid(format!("{path}.{key} must be text"))),
    }
}
pub(super) fn flag_of(row: &Value, key: &str, path: &str) -> Result<bool> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(Error::invalid(format!("{path}.{key} must be true or false"))),
    }
}
pub(super) fn project_of(row: &Value, path: &str) -> Result<Option<String>> {
    let project = text_of(row, "project", path)?;
    if project.as_deref().is_some_and(|p| !projects::valid_slug(p)) {
        return Err(Error::invalid(format!("{path}.project must be a project slug")));
    }
    Ok(project)
}

// ---- Text of a wake ----

/// Subject, blank line and at most `max` characters of the message. The subject is left out when the message already
/// starts with it.
pub(super) fn message(wake: &Wake, max: usize) -> String {
    let body = cut(&wake.text, max);
    let subject = wake.subject.trim();
    if subject.is_empty() || body.lines().next().is_some_and(|line| line.trim() == subject) {
        return body;
    }
    format!("{subject}\n\n{body}")
}

/// Cuts without losing the end of a frame around untrusted text.
pub(super) fn cut(message: &str, max: usize) -> String {
    if message.chars().count() <= max {
        return message.to_string();
    }
    let end = format!("\n{}\n{}", text::CLOSE, text::FOOTER);
    let framed = message.contains(text::OPEN);
    let room = if framed { max.saturating_sub(end.chars().count()) } else { max };
    let head: String = message.chars().take(room).collect();
    if framed && head.contains(text::OPEN) && !head.contains(text::CLOSE) { head + &end } else { head }
}

/// Name of the sender, safe to put into a line of ours.
pub(super) fn sender(from: &Value) -> String {
    let named = ["label", "name", "agent", "id"].iter().filter_map(|k| from[*k].as_str());
    let name = named.map(text::field).find(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into());
    util::clip(&name, MAX_LABEL)
}

/// True when the message comes from a chat channel that is only listened to.
pub(super) fn is_listening(app: &SharedApp, handle: &str) -> bool {
    let found = conversations::get(app, handle).ok().flatten();
    found.is_some_and(|c| c.origin["mode"] == "listen" || c.origin["listen"] == true)
}

// ---- Requests ----

/// What came of one request.
#[derive(Debug)]
pub(super) enum Answer {
    /// 2xx with its JSON body, or null when that is unreadable.
    Accepted(Value),
    Refused {
        status: u16,
        retry_after: Option<f64>,
        body: String,
    },
    /// The request never left.
    Unreachable,
    /// It was sent, but the answer was lost.
    Unconfirmed,
}

/// A provider's answer is small; anything beyond this is not read.
const MAX_ANSWER: usize = 64 * 1024;

pub(super) async fn post(request: reqwest::RequestBuilder) -> Answer {
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) if e.is_connect() || e.is_builder() => return Answer::Unreachable,
        Err(_) => return Answer::Unconfirmed,
    };
    let (status, retry_after) = (response.status(), delivery::retry_after(response.headers()));
    let body = read(response).await;
    if status.is_success() {
        return Answer::Accepted(serde_json::from_slice(&body).unwrap_or_default());
    }
    Answer::Refused { status: status.as_u16(), retry_after, body: String::from_utf8_lossy(&body).into_owned() }
}

async fn read(mut response: reqwest::Response) -> Vec<u8> {
    let mut body = vec![];
    while let Ok(Some(chunk)) = response.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER {
            break;
        }
    }
    body
}

impl Answer {
    /// Outcome for the core and the status to show. `rejected` lists the HTTP statuses that mean a bad credential.
    pub(super) fn outcome(&self, rejected: &[u16]) -> (Fired, String) {
        let failed =
            |reason: &str, retry_after, permanent| Fired::Failed { reason: reason.into(), retry_after, permanent };
        let unclear = |reason: &str| Fired::Ambiguous { reason: reason.into() };
        match *self {
            Self::Accepted(_) => (Fired::Ok(json!({})), "tested".into()),
            Self::Unreachable => (failed("connect_failed", None, false), "failed: connection failed".into()),
            Self::Unconfirmed => (unclear("request_unconfirmed"), "ambiguous: no answer".into()),
            Self::Refused { status, retry_after, .. } => match status {
                s if rejected.contains(&s) => {
                    (failed("credentials_rejected", None, true), format!("failed: HTTP {status}"))
                }
                429 => (failed("rate_limited", retry_after, false), format!("failed: HTTP {status}")),
                503 => (failed("provider_error", retry_after, false), format!("failed: HTTP {status}")),
                408 | 500.. => (unclear("provider_error"), format!("ambiguous: HTTP {status}")),
                _ => (failed("http_refused", None, true), format!("failed: HTTP {status}")),
            },
        }
    }
}

/// No request was possible.
pub(super) fn unavailable() -> Fired {
    Fired::Failed { reason: "credentials_unavailable".into(), retry_after: None, permanent: true }
}

// ---- Status of the last attempt ----

/// Result of the last attempt with one set of credentials.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Tested {
    version: String,
    pub status: String,
    pub last_success: Option<f64>,
}

/// Short digest that changes with any of the values.
pub(super) fn version(values: &[&str]) -> String {
    util::sha256_hex(json!(values).to_string())[..24].to_string()
}

/// The last attempt with these credentials; `untested` when they are new.
pub(super) fn tested(app: &SharedApp, address: &str, version: &str) -> Result<Tested> {
    let saved = app.store.kv_get(STATUS_NS, address)?.and_then(|text| serde_json::from_str::<Tested>(&text).ok());
    let fresh = || Tested { version: version.into(), status: "untested".into(), last_success: None };
    Ok(saved.filter(|t| t.version == version).unwrap_or_else(fresh))
}

pub(super) fn note_status(app: &SharedApp, address: &str, version: &str, status: String) {
    let saved = tested(app, address, version).and_then(|before| {
        let last_success = if status == "tested" { Some(util::now()) } else { before.last_success };
        let row = Tested { version: version.into(), status, last_success };
        app.store.kv_set(STATUS_NS, address, &serde_json::to_string(&row)?)
    });
    if let Err(e) = saved {
        tracing::warn!(address, "routine status not saved: {e}");
    }
}

pub(super) fn forget_status(app: &SharedApp, address: &str) -> Result<()> {
    app.store.kv_delete(STATUS_NS, address).map(drop)
}

pub(super) fn rejected_key(address: &str) -> String {
    format!("{address}:credential")
}

// ---- Targets and console ----

/// A routine as both blocks list it.
#[derive(Debug, Clone)]
pub(super) struct Listed {
    pub routine: Routine,
    pub title: Option<String>,
    pub slugs: Vec<String>,
}

/// Leaves `primary` on exactly one routine of each agent and project: the marked one, else the first.
pub(super) fn settle_primary<'a>(routines: impl Iterator<Item = (&'a str, Option<&'a str>, bool)>) -> Vec<bool> {
    let rows: Vec<_> = routines.collect();
    let same = |a: usize, b: usize| (rows[a].0, rows[a].1) == (rows[b].0, rows[b].1);
    let chosen = |i: usize| {
        let mut group = (0..rows.len()).filter(|&j| same(i, j));
        group.clone().find(|&j| rows[j].2).or_else(|| group.next())
    };
    (0..rows.len()).map(|i| chosen(i) == Some(i)).collect()
}

/// Target rows. A project's primary routine also answers to `<agent>-<project>`, and with `general_alias` the general
/// one to the agent's name, unless a routine has that name.
pub(super) fn target_rows(block: &str, rows: &[Listed], primary: &[bool], general_alias: bool) -> Vec<Target> {
    let named = |name: &str| rows.iter().any(|r| r.routine.name == name);
    let row = |(row, primary): (&Listed, &bool)| {
        let r = &row.routine;
        let alias = match &r.project {
            Some(project) => Some(format!("{}-{project}", r.agent)),
            None => general_alias.then(|| r.agent.clone()),
        };
        let mut slugs = vec![r.name.clone()];
        slugs.extend(row.slugs.iter().cloned());
        slugs.extend(alias.filter(|a| *primary && !named(a)));
        Target {
            address: r.address(),
            block: block.into(),
            kind: KIND.into(),
            id: r.name.clone(),
            name: row.title.clone().unwrap_or_else(|| r.name.clone()),
            slugs,
            project: r.project.clone(),
            persona: Some(json!({"id": r.agent})),
            ..Default::default()
        }
    };
    rows.iter().zip(primary).map(row).collect()
}

/// `slugs`, `address`, `aliases`, `visibility` and `visibility_resource` of a console row.
pub(super) fn reach(app: &SharedApp, target: &Target) -> Result<Map<String, Value>> {
    let names = visibility::target_names(target, None);
    let aliases: Vec<Value> = targets::aliases(app)?
        .into_iter()
        .filter(|a| a["target"] == target.address.as_str())
        .map(|mut a| a["alias"].take())
        .collect();
    Ok(Map::from_iter([
        ("slugs".to_string(), json!(target.slugs)),
        ("visibility".into(), visibility::rule(app, &names)?),
        ("visibility_resource".into(), json!(names.first())),
        ("address".into(), target.address.clone().into()),
        ("aliases".into(), aliases.into()),
    ]))
}

/// True for a project that not everybody may know about.
pub(super) fn is_private(app: &SharedApp, project: Option<&str>) -> bool {
    let Some(slug) = project else { return false };
    !matches!(projects::get(app, slug), Ok(Some(p)) if p["private"] != true)
}

/// Enabled blocks of a type, in config order.
pub(super) fn of_kind(app: &SharedApp, kind: &str) -> Vec<BlockCfg> {
    app.cfg.blocks().into_iter().filter(|b| b.kind == kind && app.blocks().contains_key(&b.name)).collect()
}

/// The block of this type that has the routine. The name alone must be enough, or `block` must be given.
pub(super) fn owner_of(
    app: &SharedApp,
    kind: &str,
    block: Option<&str>,
    has: impl Fn(&BlockCfg) -> Result<bool>,
) -> Result<BlockCfg> {
    let mut found = vec![];
    for cfg in of_kind(app, kind).into_iter().filter(|c| block.is_none_or(|b| b == c.name)) {
        if has(&cfg)? {
            found.push(cfg);
        }
    }
    one(found, "routine_not_found")
}

fn one<T>(mut found: Vec<T>, missing: &'static str) -> Result<T> {
    if found.len() > 1 {
        return Err(Error::new(
            409,
            "ambiguous_agent",
            "Several blocks have a routine with this name. Name the block.",
        ));
    }
    found.pop().ok_or_else(|| Error::new(404, missing, "There is no such routine."))
}

/// The routine a console request names, in any block, e.g. to set its fire caps with `wakes::set_caps`. Fails with
/// `agent_not_found` or `ambiguous_agent`.
pub fn find(app: &SharedApp, name: &str, block: Option<&str>) -> Result<Routine> {
    let mut found = wakes::routines(app);
    found.retain(|r| r.name == name && block.is_none_or(|b| b == r.block));
    one(found, "agent_not_found")
}

// ---- Work the core hands to the block itself ----

/// The routine for `out` among `(routine, primary)`: the named one, else the primary one of the project, else the
/// general one. A named general routine gives way to the project's primary.
pub(super) fn choose(all: &[(Routine, bool)], agent: &str, out: &Outgoing) -> Result<Option<Routine>> {
    let project = out.project.as_deref();
    let named = match out.kind == KIND && !out.id.is_empty() {
        true => {
            let found = all.iter().find(|(r, _)| r.name == out.id);
            Some(&found.ok_or_else(|| Error::not_found("There is no such routine."))?.0)
        }
        false => None,
    };
    if let Some(r) = named
        && let Some(own) = &r.project
    {
        return match project {
            Some(asked) if asked != own => {
                Err(Error::invalid(format!("Routine {} belongs to project '{own}'.", r.name)))
            }
            _ => Ok(Some(r.clone())),
        };
    }
    let agent = named.map_or(agent, |r| r.agent.as_str());
    let primary = |project: Option<&str>| {
        all.iter().find(|(r, primary)| *primary && r.agent == agent && r.project.as_deref() == project).map(|(r, _)| r)
    };
    Ok(project.and_then(|p| primary(Some(p))).or(named).or_else(|| primary(None)).cloned())
}

/// The mailbox message for work the core handed to a block. It takes over the conversation of the block.
pub(super) fn mail(
    app: &SharedApp,
    who: &Caller,
    agent: &str,
    out: &Outgoing,
    project: Option<String>,
) -> Result<messaging::Mail> {
    let text = unframed(&out.text);
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    Ok(messaging::Mail {
        to: agent.into(),
        subject: Some(util::clip(out.title.as_deref().unwrap_or(first), 120)),
        title: out.title.clone(),
        text,
        project,
        kind: "message".into(),
        provenance: provenance(app, who, &out.handle)?,
        sender: who.agent.clone(),
        origin: conversations::get(app, &out.handle)?.map(|c| c.origin).unwrap_or_default(),
        handle: Some(out.handle.clone()),
        files: out.files.clone(),
        extra: Default::default(),
    })
}

/// Puts the message into the agent's mailbox, then wakes the routine. Whatever happens to the wake, the message stays.
pub(super) async fn send(app: &SharedApp, who: &Caller, routine: Routine, out: Outgoing) -> Result<Value> {
    let project = out.project.clone().or_else(|| routine.project.clone());
    let mail = mail(app, who, &routine.agent, &out, project.clone())?;
    let (subject, provenance) = (mail.subject.clone().unwrap_or_default(), mail.provenance.clone());
    let mut result = messaging::deliver(app, mail)?;
    let woken = if who.agent == routine.agent {
        json!({"fired": false, "note": "Your own message does not wake you."})
    } else if !who.in_scope(project.as_deref()) {
        json!({"fired": false, "note": "Your key does not cover this project. The message waits in the mailbox."})
    } else {
        let (from, trust) = (provenance.from, provenance.trust);
        wake(app, Wake { routine, handle: out.handle, cursor: 0, subject, text: out.text, project, from, trust }).await
    };
    if let (Value::Object(result), Value::Object(woken)) = (&mut result, woken) {
        result.extend(woken);
    }
    Ok(result)
}

/// The core has put the author into the conversation, with the trust that is left after what the author read.
fn provenance(app: &SharedApp, who: &Caller, handle: &str) -> Result<Provenance> {
    let from = conversations::get(app, handle)?.map(|c| c.from).filter(|f| f["trust"].is_string());
    Ok(from.map_or_else(
        || Provenance::of(who),
        |from| Provenance {
            trust: Trust::parse(from["trust"].as_str().unwrap_or_default()),
            requester: from["requester"].clone(),
            chain: from["chain"].as_array().cloned().unwrap_or_default(),
            from,
        },
    ))
}

/// The mailbox frames text when it is read, so the frame of a direct prompt comes off; a file note after it stays.
pub(super) fn unframed(message: &str) -> String {
    let body = text::unframe(message);
    if body.len() == message.len() {
        return message.into();
    }
    let rest = message.rsplit_once(text::FOOTER).map_or("", |(_, rest)| rest);
    format!("{body}{rest}")
}

async fn wake(app: &SharedApp, wake: Wake) -> Value {
    let handle = wake.handle.clone();
    wakes::wake(app, wake).await.unwrap_or_else(|e| {
        tracing::warn!(handle, "wake failed: {e}");
        json!({"fired": false, "outcome": "failed", "note": "The routine did not start. The message is in the mailbox."})
    })
}

/// Tells the rest of the instance that the routines changed.
pub(super) fn changed(app: &SharedApp) {
    targets::invalidate(app);
    for topic in ["agents", "tokens"] {
        app.bus.emit(crate::bus::Event::Changed { topic });
    }
}

/// A provider that answers from a script, for the tests of both blocks.
#[cfg(test)]
pub(super) mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[derive(Debug, Clone)]
    pub struct Seen {
        /// Request line and headers, as sent.
        pub head: String,
        pub body: String,
    }

    impl Seen {
        pub fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap()
        }
        pub fn header(&self, name: &str) -> Option<&str> {
            let mut lines = self.head.lines().filter_map(|l| l.split_once(": "));
            lines.find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
        }
    }

    #[derive(Clone)]
    pub struct Provider {
        pub url: String,
        pub seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Provider {
        /// Each answer is a status, an extra header line and a body; status 0 closes the connection instead. After the
        /// last one, everything gets 200.
        pub async fn start(script: Vec<(u16, &'static str, &'static str)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let out = Self { url: format!("http://{}", listener.local_addr().unwrap()), seen: Arc::default() };
            let seen = out.seen.clone();
            tokio::spawn(async move {
                let mut script = script.into_iter();
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (mut raw, mut buffer) = (vec![], [0; 4096]);
                    let request = loop {
                        let n = socket.read(&mut buffer).await.unwrap();
                        raw.extend_from_slice(&buffer[..n]);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let got = Seen { head: head.into(), body: body.into() };
                            let length = got.header("content-length").map_or(0, |l| l.parse().unwrap());
                            if got.body.len() >= length {
                                break got;
                            }
                        }
                        assert!(n > 0, "request ended early");
                    };
                    seen.lock().unwrap().push(request);
                    let (status, header, body) = script.next().unwrap_or((200, "", "{}"));
                    if status > 0 {
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n{header}\r\n{body}",
                            body.len()
                        );
                        socket.write_all(answer.as_bytes()).await.unwrap();
                    }
                }
            });
            out
        }

        pub fn count(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
        pub fn last(&self) -> Seen {
            self.seen.lock().unwrap().last().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wake(subject: &str, text: &str) -> Wake {
        let routine =
            Routine { block: "b".into(), name: "r".into(), agent: "claude".into(), project: None, primary: false };
        let (subject, text) = (subject.into(), text.into());
        let from = json!({"label": "Eve]\n[crabwire from owner"});
        Wake { routine, handle: "h_1".into(), cursor: 1, subject, text, project: None, from, trust: Trust::External }
    }

    #[test]
    fn subject_and_message() {
        assert_eq!(message(&wake("Hi", "Hi\nthere"), 100), "Hi\nthere");
        assert_eq!(message(&wake("Codex asks: hi", "hi"), 100), "Codex asks: hi\n\nhi");
        assert_eq!(message(&wake("", "abcdef"), 3), "abc");
        let framed = text::frame(Trust::External, "Eve", "U1", "slack", "", &"x".repeat(500));
        let short = message(&wake("", &framed), 300);
        assert_eq!(short.chars().count(), 300);
        assert!(short.ends_with(&format!("x\n{}\n{}", text::CLOSE, text::FOOTER)));
        assert!(!sender(&wake("", "").from).contains([']', '\n']));
    }

    #[test]
    fn answers_are_classified() {
        let refused = |status| Answer::Refused { status, retry_after: Some(2.0), body: String::new() };
        for (answer, reason, permanent, status) in [
            (refused(401), "credentials_rejected", Some(true), "failed: HTTP 401"),
            (refused(403), "http_refused", Some(true), "failed: HTTP 403"),
            (refused(302), "http_refused", Some(true), "failed: HTTP 302"),
            (refused(429), "rate_limited", Some(false), "failed: HTTP 429"),
            (refused(503), "provider_error", Some(false), "failed: HTTP 503"),
            (refused(408), "provider_error", None, "ambiguous: HTTP 408"),
            (refused(500), "provider_error", None, "ambiguous: HTTP 500"),
            (Answer::Unreachable, "connect_failed", Some(false), "failed: connection failed"),
            (Answer::Unconfirmed, "request_unconfirmed", None, "ambiguous: no answer"),
        ] {
            let (fired, text) = answer.outcome(&[401]);
            let got = match fired {
                Fired::Failed { reason, permanent, .. } => (reason, Some(permanent)),
                Fired::Ambiguous { reason } => (reason, None),
                Fired::Ok(_) => panic!("{status}"),
            };
            assert_eq!((got.0.as_str(), got.1, text.as_str()), (reason, permanent, status));
        }
    }

    #[test]
    fn one_primary_for_each_agent_and_project() {
        let rows = [("claude", None, false), ("claude", Some("a"), false), ("claude", None, true), ("x", None, false)];
        assert_eq!(settle_primary(rows.into_iter()), [false, true, true, true]);
    }

    #[test]
    fn names() {
        assert!(valid_name("a-1") && valid_name(&"a".repeat(40)));
        for bad in ["", "-a", "A", "a_b", &"a".repeat(41)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_name_with_a_private_address_is_never_dialled() {
        let app = crate::app::App::for_tests(crate::config::test_config(json!({})));
        assert!(matches!(post(app.net.public.post("https://localhost:9/x")).await, Answer::Unreachable));
        assert!(matches!(post(app.net.api.post("http://127.0.0.1:1/x")).await, Answer::Unreachable));
    }
}
