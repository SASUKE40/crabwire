//! iMessage on a Mac: reads the Messages database and sends with AppleScript (11.15).

use super::{
    Capability, Ctx, Job, NoJob, action, exact_args, fail, manifest,
    proc::{Env, Spec},
    shared::lock,
    unknown_action,
};
use crate::{Error, Result, util};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

mod chat_db;
use chat_db::{Database, Message, ReadError};

/// Gets the handle and the text as arguments, so neither is ever part of the script.
const SCRIPT: &str = r#"on run argv
    set theHandle to item 1 of argv
    set theText to item 2 of argv
    tell application "Messages"
        set theAccount to 1st account whose service type = iMessage
        send theText to participant theHandle of theAccount
    end tell
end run"#;
const CHECK: Duration = Duration::from_millis(500);
const ECHO_TTL: Duration = Duration::from_secs(120);
const ECHOES: usize = 2048;
const TEXT_LIMIT: usize = 8000;

pub fn all() -> Vec<Arc<dyn Capability>> {
    vec![Arc::new(IMessage::new(Env::process(), "/usr/bin/osascript".into(), cfg!(target_os = "macos")))]
}

pub struct IMessage {
    env: Env,
    database: Database,
    osascript: PathBuf,
    supported: bool,
    /// Counts the watches; an older one ends when it changes.
    watches: watch::Sender<u64>,
    echoes: Echoes,
    sending: tokio::sync::Mutex<()>,
}

/// Texts that show up in a chat with oneself without being new.
#[derive(Default)]
struct Echoes(Mutex<Vec<(Instant, String)>>);

impl Echoes {
    fn key(text: &str, from_me: bool) -> String {
        format!("{from_me}{}", util::sha256_hex(text.trim()))
    }
    fn expect(&self, text: &str, from_me: bool) {
        let mut known = lock(&self.0);
        known.retain(|e| e.0.elapsed() < ECHO_TTL);
        if known.len() >= ECHOES {
            known.remove(0);
        }
        known.push((Instant::now(), Self::key(text, from_me)));
    }
    fn contains(&self, text: &str, from_me: bool) -> bool {
        let key = Self::key(text, from_me);
        lock(&self.0).iter().any(|e| e.0.elapsed() < ECHO_TTL && e.1 == key)
    }
}

/// A phone number as `+` and 7 to 15 digits, or an email address in lower case.
fn normal_handle(raw: &str) -> Option<String> {
    static EMAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[a-z0-9._%+-]{1,64}@[a-z0-9-]{1,63}(\.[a-z0-9-]{1,63})+\z").unwrap());
    static PHONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\+[0-9]{7,15}\z").unwrap());
    let handle = raw.trim().to_lowercase();
    if handle.contains('@') {
        return EMAIL.is_match(&handle).then_some(handle);
    }
    let digits: String =
        handle.chars().filter(|c| !c.is_whitespace() && !matches!(c, '(' | ')' | '-' | '.' | '/')).collect();
    let phone = if digits.starts_with('+') { digits } else { format!("+{digits}") };
    PHONE.is_match(&phone).then_some(phone)
}

fn no_access() -> Error {
    fail("Give crabwire Companion Full Disk Access in System Settings, under Privacy & Security, to read Messages.")
}

struct Watch {
    after: i64,
    handles: Vec<String>,
    limit: Duration,
}

impl Watch {
    fn parse(args: &Value) -> Result<Self> {
        let map = exact_args(args, &["after", "handles", "max_s"])?;
        let after = map["after"].as_i64().filter(|n| *n >= 0).ok_or_else(|| fail("Pass after as 0 or more."))?;
        let limit = map["max_s"].as_u64().filter(|n| (1..=840).contains(n));
        let limit = limit.ok_or_else(|| fail("Pass max_s between 1 and 840."))?;
        let handles = map["handles"].as_array().filter(|h| (1..=8).contains(&h.len()));
        let handles = handles.and_then(|h| h.iter().map(|h| normal_handle(h.as_str()?)).collect::<Option<_>>());
        let handles = handles.ok_or_else(|| fail("Pass 1 to 8 phone numbers or email addresses as handles."))?;
        Ok(Self { after, handles, limit: Duration::from_secs(limit) })
    }
}

impl IMessage {
    pub(crate) fn new(env: Env, osascript: PathBuf, supported: bool) -> Self {
        let database = Database::new(env.home().join("Library/Messages/chat.db"));
        Self {
            env,
            database,
            osascript,
            supported,
            watches: watch::Sender::new(0),
            echoes: Echoes::default(),
            sending: tokio::sync::Mutex::new(()),
        }
    }

    fn ensure_supported(&self) -> Result<()> {
        if self.supported { Ok(()) } else { Err(fail("iMessage needs a Mac.")) }
    }

    async fn status(&self) -> Value {
        let state = async { Ok::<_, ReadError>((self.newest().await?, self.database.accounts().await?)) };
        match state.await {
            Ok((cursor, accounts)) => json!({"ready": true, "cursor": cursor, "accounts": accounts}),
            Err(_) => json!({"ready": false, "cursor": 0, "reason": no_access().message}),
        }
    }

    async fn newest(&self) -> Result<i64, ReadError> {
        let mut tries = 0;
        loop {
            match self.database.newest().await {
                Err(ReadError::Busy) if tries < 6 => tries += 1,
                result => return result,
            }
            tokio::time::sleep(CHECK).await;
        }
    }

    async fn watch(&self, job: &dyn Job, args: &Value) -> Result<Value> {
        let Watch { after, handles, limit } = Watch::parse(args)?;
        let end = Instant::now() + limit;
        self.watches.send_modify(|n| *n += 1);
        let mut newer = self.watches.subscribe();
        let newest = self.newest().await.map_err(|_| no_access())?;
        // A cursor from another database would hide everything.
        let mut cursor = if after == 0 { newest } else { after.min(newest) };
        job.progress(json!({"cursor": cursor})).await?;
        let mut seen = None;
        loop {
            let stamp = self.database.stamp();
            if seen.as_ref() != Some(&stamp) {
                match self.database.after(cursor).await {
                    Ok(batch) => {
                        for message in &batch.messages {
                            if let Some(frame) = self.accept(message, &batch.accounts, &handles) {
                                job.progress(frame).await?;
                            }
                        }
                        cursor = batch.cursor;
                        if batch.more {
                            continue;
                        }
                        // An unfinished row is looked at again even if nothing else changes.
                        seen = (!batch.unfinished).then_some(stamp);
                    }
                    Err(ReadError::Busy) => {}
                    Err(ReadError::Denied) => return Err(no_access()),
                }
            }
            tokio::select! {
                () = tokio::time::sleep_until(end) => break,
                _ = newer.changed() => break,
                () = tokio::time::sleep(CHECK) => {}
            }
        }
        Ok(json!({"cursor": cursor}))
    }

    /// The progress frame of a message that is for crabwire.
    fn accept(&self, m: &Message, accounts: &[String], handles: &[String]) -> Option<Value> {
        let text = m.text.replace('\u{fffc}', "");
        let service = ["iMessage", "SMS"].contains(&m.service.as_str());
        if m.group || m.reaction || !service || text.trim().is_empty() {
            return None;
        }
        let chat = normal_handle(&m.chat)?;
        let handle = if m.from_me { chat.clone() } else { normal_handle(&m.handle)? };
        if !handles.contains(&handle) {
            return None;
        }
        let with_oneself = accounts.contains(&chat) || normal_handle(&m.account).is_some_and(|a| a == chat);
        if m.from_me && !with_oneself {
            return None;
        }
        if with_oneself {
            if self.echoes.contains(&text, m.from_me) {
                return None;
            }
            // Messages keeps what one writes to oneself as sent and as received.
            self.echoes.expect(&text, !m.from_me);
        }
        Some(json!({
            "rowid": m.rowid, "guid": m.guid, "handle": handle, "chat_guid": m.chat_guid, "text": text,
            "date_unix": m.date_unix, "from_me": m.from_me, "service": m.service,
        }))
    }

    async fn send(&self, args: &Value) -> Result<Value> {
        let map = exact_args(args, &["handle", "text"])?;
        let handle = map["handle"].as_str().and_then(normal_handle);
        let handle = handle.ok_or_else(|| fail("Pass a phone number or email address as handle."))?;
        let ok = |t: &&str| {
            let clean = t.chars().all(|c| !c.is_control() || matches!(c, '\n' | '\t' | '\r'));
            clean && !t.trim().is_empty() && t.chars().count() <= TEXT_LIMIT
        };
        let text = map["text"].as_str().filter(ok);
        let text = text.ok_or_else(|| fail(format!("Pass text of 1 to {TEXT_LIMIT} characters.")))?;
        let _one = self.sending.lock().await;
        // The copy can be in the database before the script ends.
        self.echoes.expect(text, true);
        self.echoes.expect(text, false);
        let spec = Spec::new(&self.osascript, &["-e", SCRIPT, "--", &handle, text]);
        let failed = || fail("Messages could not send the reply.");
        let out = spec.env(self.env.child(&[])).timeout(30.0).run().await.map_err(|_| failed())?;
        match out.code {
            Some(0) => Ok(json!({"sent": true})),
            _ if out.stderr.trim_end().ends_with("(-1743)") => Err(fail(
                "Allow crabwire Companion to control Messages in System Settings, under Privacy & Security, Automation.",
            )),
            _ => Err(failed()),
        }
    }
}

#[async_trait::async_trait]
impl Capability for IMessage {
    fn name(&self) -> &'static str {
        "imessage"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        if let Err(e) = self.ensure_supported() {
            return Some(e.message);
        }
        self.newest().await.err().map(|_| no_access().message)
    }

    /// Also without access to the database, which the user may give later.
    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let text = json!({"type": "string", "minLength": 1, "maxLength": TEXT_LIMIT});
        let handle = json!({"type": "string"});
        let watch = json!({
            "after": {"type": "integer", "minimum": 0},
            "handles": {"type": "array", "items": handle, "minItems": 1, "maxItems": 8},
            "max_s": {"type": "integer", "minimum": 1, "maximum": 840},
        });
        let actions = json!({
            "status": action("Tell whether Messages can be read.", json!({})),
            "watch": action("Report new messages from the given handles.", watch),
            "send": action("Send a message.", json!({"handle": handle, "text": text})),
        });
        self.supported.then(|| manifest("1", "iMessage", "Read and send iMessages on this Mac.", actions, &[]))
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        self.invoke_job(ctx, &NoJob, action, args).await
    }

    async fn invoke_job(&self, _ctx: &Ctx, job: &dyn Job, action: &str, args: Value) -> Result<Value> {
        self.ensure_supported()?;
        match action {
            "status" => {
                exact_args(&args, &[])?;
                Ok(self.status().await)
            }
            "watch" => self.watch(job, &args).await,
            "send" => self.send(&args).await,
            _ => Err(unknown_action()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
