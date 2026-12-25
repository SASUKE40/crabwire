//! Reading a thread's event stream and deciding which handle an entry belongs to.

use super::{
    Hub,
    api::{Failure, KeyState, scrub},
    lock,
    read::{Message, pull_requests, question},
    store::{self, Answer, Delivery, Follow},
};
use crate::{
    Error, Result,
    app::SharedApp,
    companion::client::sse,
    core::{conversations, delivery, messaging, messaging::BlockReply, notices},
    types::Trust,
    util,
};
use serde_json::{Map, Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

const MAX_WAIT_S: f64 = 60.0;
const MAX_FAILURES: u32 = 30;
const MAX_ROUNDS: u32 = 3;
const MAX_REPLY: usize = 20_000;
const RECONCILE: usize = 100;

/// Why a connection ended.
#[derive(Debug, PartialEq)]
enum End {
    /// No open handle needs the thread.
    Idle,
    /// Worth another try, after the pause the server asked for.
    Broken(Option<f64>),
    /// The server does not know the cursor.
    Stale,
    /// The server says that the stream is over.
    Done,
    /// Trying again cannot help.
    Fatal(&'static str),
}

impl From<Failure> for End {
    fn from(f: Failure) -> Self {
        match f {
            Failure::NoKey => Self::Fatal("no_key"),
            Failure::Status { status: 401, .. } => Self::Fatal("unauthorized"),
            Failure::Status { status: 403, .. } => Self::Fatal("forbidden"),
            Failure::Status { status: 404, .. } => Self::Fatal("not_found"),
            Failure::Status { retry_after, .. } => Self::Broken(retry_after),
            _ => Self::Broken(None),
        }
    }
}

/// The store failed: the cursor stays where it was, so the frame comes again.
impl From<Error> for End {
    fn from(e: Error) -> Self {
        tracing::warn!("Capy frame not stored: {e}");
        Self::Broken(None)
    }
}

pub(super) fn notice_key(handle: &str) -> String {
    format!("capy:follow:{handle}")
}

fn is_rest(status: &str, new_thread: bool) -> bool {
    matches!(status, "idle" | "archived" | "done") || (status == "waiting" && !new_thread)
}

/// An item for the owner of a handle.
#[derive(Default)]
pub(super) struct Note {
    pub kind: &'static str,
    pub text: String,
    pub final_: bool,
    /// Conversation status afterwards; empty for the core's default.
    pub status: String,
    pub from: Value,
    pub extra: Map<String, Value>,
}

impl Hub {
    /// Files an item together with a change of the row. False when nobody wants it any more; the row is closed then.
    pub async fn file(
        &self,
        app: &SharedApp,
        row: &Follow,
        note: Note,
        apply: impl FnOnce(&mut Follow),
    ) -> Result<bool> {
        let gone = conversations::get(app, &row.handle)?.is_none_or(|c| c.status == "cancelled");
        let cursor = match gone {
            true => 0,
            false => {
                let mut extra = note.extra;
                extra.insert("thread_id".into(), json!(row.thread));
                let reply = BlockReply {
                    handle: row.handle.clone(),
                    text: note.text,
                    final_: note.final_,
                    kind: note.kind.into(),
                    status: note.status,
                    from: note.from,
                    trust: Some(Trust::OwnerAgent),
                    extra,
                };
                messaging::block_reply_with(app, reply, |tx| store::change(tx, &row.handle, apply).map(drop)).await?
            }
        };
        if cursor == 0 {
            store::update(app, &row.handle, |f| f.open = false)?;
        }
        Ok(cursor != 0)
    }

    /// Starts the reader of a thread unless one runs.
    pub fn follow(self: &Arc<Self>, app: &SharedApp, thread: &str) {
        let mut active = lock(&self.following);
        if active.contains_key(thread) {
            return;
        }
        let stop = Arc::new(Notify::new());
        active.insert(thread.into(), stop.clone());
        let reader = Reader {
            hub: self.clone(),
            app: app.clone(),
            thread: thread.into(),
            stop,
            record: None,
            status: String::new(),
            failures: 0,
            rounds: 0,
            reconciled: false,
        };
        tokio::spawn(reader.run());
    }

    /// Ends handles that are older than the configured time, of one thread or of all.
    pub async fn expire(&self, app: &SharedApp, thread: Option<&str>) -> Result<()> {
        let rows = match thread {
            Some(thread) => store::open_in(app, self.name(), thread)?,
            None => store::all_open(app, self.name())?,
        };
        for row in rows.iter().filter(|r| r.created_at + self.settings.ttl_s < util::now()) {
            let note = Note {
                kind: "status",
                text: "This work is older than the time limit, so crabwire no longer follows it.".into(),
                status: "expired".into(),
                from: json!({"kind": "capy_thread", "thread_id": row.thread}),
                extra: Map::from_iter([("status".to_string(), "expired".into())]),
                ..Default::default()
            };
            if self.file(app, row, note, |f| f.open = false).await? {
                conversations::update(app, &row.handle, |c| c.open = false)?;
            }
            notices::clear(app, &notice_key(&row.handle));
        }
        Ok(())
    }
}

/// Reads one thread for all of its open handles.
struct Reader {
    hub: Arc<Hub>,
    app: SharedApp,
    thread: String,
    stop: Arc<Notify>,
    /// The thread as Capy last described it.
    record: Option<Value>,
    status: String,
    /// Failures in a row.
    failures: u32,
    /// Series of failures without progress.
    rounds: u32,
    reconciled: bool,
}

impl Reader {
    async fn run(mut self) {
        loop {
            let left = match self.read().await {
                None => self.leave(false),
                Some(why) => {
                    tracing::warn!(thread = self.thread, why, "following a Capy thread stopped");
                    match self.report(why).await {
                        Ok(()) => self.leave(true),
                        Err(e) => {
                            tracing::error!("stopped thread not reported: {e}");
                            lock(&self.hub.following).remove(&self.thread);
                            true
                        }
                    }
                }
            };
            if left {
                return;
            }
            (self.failures, self.rounds, self.reconciled) = (0, 0, false);
        }
    }

    /// Ends this reader unless a handle came in meanwhile. Whoever adds a handle looks at the same map, so none is
    /// left without a reader.
    fn leave(&self, gave_up: bool) -> bool {
        let mut active = lock(&self.hub.following);
        let rows = store::open_in(&self.app, self.hub.name(), &self.thread).unwrap_or_default();
        if rows.iter().any(|r| !gave_up || !r.state.reported) {
            return false;
        }
        active.remove(&self.thread);
        true
    }

    /// Reads until no handle is open, or returns the reason for giving up.
    async fn read(&mut self) -> Option<&'static str> {
        loop {
            let end = match self.connect().await {
                Ok(end) | Err(end) => end,
            };
            let end = match end {
                End::Stale | End::Done => match self.catch_up(end == End::Stale).await {
                    Ok(end) | Err(end) => end,
                },
                end => end,
            };
            let after = match end {
                End::Idle => return None,
                End::Fatal(why) => return Some(why),
                End::Broken(after) => after,
                End::Stale | End::Done => None,
            };
            self.failures += 1;
            if self.failures > MAX_FAILURES {
                self.rounds += 1;
                if self.rounds > MAX_ROUNDS {
                    return Some("connection_lost");
                }
                self.failures = 1;
            }
            let _ = tokio::time::timeout(self.pause(after), self.stop.notified()).await;
        }
    }

    fn pause(&self, after: Option<f64>) -> Duration {
        let doubled = self.hub.settings.reconnect_base_s * f64::from(1u32 << (self.failures - 1).min(16));
        let jitter = 0.5 + f64::from(util::random_bytes::<1>()[0]) / 510.0;
        let own = doubled.min(MAX_WAIT_S) * jitter;
        Duration::from_secs_f64(after.map_or(own, |s| s.clamp(0.0, MAX_WAIT_S)))
    }

    /// One connection.
    async fn connect(&mut self) -> Result<End, End> {
        self.hub.expire(&self.app, Some(&self.thread)).await?;
        let rows = store::open_in(&self.app, self.hub.name(), &self.thread)?;
        // A handle without a cursor needs the thread from its beginning.
        let Some(cursor) = rows.iter().map(|r| r.cursor.clone()).min() else { return Ok(End::Idle) };
        let key = self.hub.settings.read_key(&self.app).ok_or(End::Fatal("no_key"))?;
        let url = format!("{}/threads/{}/stream", self.hub.settings.api_base, self.thread);
        let mut request = self.hub.stream.get(url).bearer_auth(&key.value).header("accept", "text/event-stream");
        if let Some(cursor) = &cursor {
            request = request.header("last-event-id", cursor);
        }
        let mut response = request.send().await.map_err(|_| End::Broken(None))?;
        match response.status().as_u16() {
            200..=299 => {}
            400 if cursor.is_some() => return Ok(End::Stale),
            status => {
                if status == 401 {
                    self.hub.note_key(&self.app, &key, KeyState::Rejected);
                }
                let retry_after = delivery::retry_after(response.headers());
                return Err(Failure::Status { status, tag: String::new(), retry_after }.into());
            }
        }
        let mut parser = sse::Parser::default();
        loop {
            let chunk = tokio::select! {
                _ = self.stop.notified() => {
                    if store::open_in(&self.app, self.hub.name(), &self.thread)?.is_empty() {
                        return Ok(End::Idle);
                    }
                    continue;
                }
                chunk = response.chunk() => chunk,
            };
            let Ok(Some(chunk)) = chunk else { return Ok(End::Broken(None)) };
            for frame in parser.feed(&chunk).map_err(|_| End::Broken(None))? {
                let data = scrub(&key, frame.data.unwrap_or_default());
                if let Some(end) = self.frame(frame.event.as_deref(), frame.id.as_deref(), &data).await? {
                    if end == End::Fatal("unauthorized") {
                        self.hub.note_key(&self.app, &key, KeyState::Rejected);
                    }
                    return Ok(end);
                }
            }
        }
    }

    async fn frame(&mut self, event: Option<&str>, id: Option<&str>, data: &str) -> Result<Option<End>, End> {
        let parse = || serde_json::from_str::<Value>(data).map_err(|_| End::Broken(None));
        match event {
            Some("heartbeat") => {
                self.failures = 0;
                self.hub.expire(&self.app, Some(&self.thread)).await?;
            }
            Some("done") => return Ok(Some(End::Done)),
            Some("error") => {
                return Ok(Some(match parse()?["code"].as_str() {
                    Some("unauthorized") => End::Fatal("unauthorized"),
                    Some("forbidden") => End::Fatal("forbidden"),
                    _ => End::Broken(None),
                }));
            }
            Some("status") => {
                let status = parse()?;
                let status = status["status"].as_str().ok_or(End::Broken(None))?;
                self.on_status(status).await?;
            }
            Some("transcript") => {
                let message = Message::parse(&parse()?).ok_or(End::Broken(None))?;
                for row in store::open_in(&self.app, self.hub.name(), &self.thread)? {
                    // Ids sort as text; what lies at or before the cursor is known.
                    if id.is_some() && row.cursor.as_deref() >= id {
                        continue;
                    }
                    self.on_message(&row.handle, id, &message).await?;
                    (self.failures, self.rounds) = (0, 0);
                }
            }
            // Live fragments and names of later versions.
            _ => return Ok(None),
        }
        let open = store::open_in(&self.app, self.hub.name(), &self.thread)?;
        Ok(open.is_empty().then_some(End::Idle))
    }

    /// Takes one entry of the transcript for one handle. `id` becomes its cursor.
    async fn on_message(&mut self, handle: &str, id: Option<&str>, message: &Message) -> Result<(), End> {
        let Some(row) = store::get(&self.app, handle)?.filter(|r| r.open) else { return Ok(()) };
        if message.source == "user" {
            return Ok(self.on_question(&row, id, message)?);
        }
        let known = !message.id.is_empty() && row.state.seen.contains(&message.id);
        let mine = message.source == "assistant" && row.owns_output() && !known;
        if !mine || message.text.trim().is_empty() {
            store::update(&self.app, handle, |f| f.advance(id))?;
            return Ok(());
        }
        let text: String = message.text.chars().take(MAX_REPLY).collect();
        let found = pull_requests(&message.text);
        let from = self.from(Some(message)).await;
        let mut all = row.clone();
        all.add_pull_requests(found.clone());
        let names: Vec<&str> = message.attachments.iter().map(|a| a.name.as_str()).collect();
        let note = Note {
            kind: "reply",
            text: text.clone(),
            from: from.clone(),
            extra: Map::from_iter([
                ("pull_requests".to_string(), json!(all.state.pull_requests)),
                ("frame_id".into(), json!(id.unwrap_or(&message.id))),
                ("attachments".into(), json!(names)),
            ]),
            ..Default::default()
        };
        let answer = Answer { text, from, attachments: message.attachments.clone() };
        let filed = self
            .hub
            .file(&self.app, &row, note, |f| {
                f.advance(id);
                f.mark_seen(&message.id);
                f.add_pull_requests(found);
                f.state.answer = Some(answer);
                f.state.reported = false;
            })
            .await?;
        if filed {
            notices::clear(&self.app, &notice_key(handle));
            // The thread came to rest before its answer was written down.
            if !row.state.new_thread && is_rest(&self.status, false) {
                self.record = None;
                self.settle(handle).await?;
            }
        }
        Ok(())
    }

    /// A message to the thread: from here on its answers belong to whoever wrote it.
    fn on_question(&self, row: &Follow, id: Option<&str>, message: &Message) -> Result<()> {
        let mine = match &message.client_key {
            Some(key) => row.state.client_keys.contains(key),
            None => !message.id.is_empty() && row.state.message_ids.contains(&message.id),
        };
        let arrived = mine && row.state.delivery != Delivery::Sent;
        store::update(&self.app, &row.handle, |f| {
            f.advance(id);
            f.state.owned = mine;
            if arrived {
                f.state.delivery = Delivery::Sent;
            }
        })?;
        if arrived {
            self.hub.confirm(&self.app, &row.handle)?;
        }
        Ok(())
    }

    async fn on_status(&mut self, status: &str) -> Result<(), End> {
        self.status = status.into();
        self.record = None;
        for row in store::open_in(&self.app, self.hub.name(), &self.thread)? {
            if row.state.status != status {
                let told = matches!(status, "waiting" | "failed") && row.owns_output();
                if told {
                    let note = Note {
                        kind: "status",
                        text: match status {
                            "waiting" => "The Capy thread is waiting.".into(),
                            _ => "The Capy thread reports a failure. It may still go on.".into(),
                        },
                        status: if status == "waiting" { status.into() } else { String::new() },
                        from: self.from(None).await,
                        extra: Map::from_iter([("status".to_string(), status.into())]),
                        ..Default::default()
                    };
                    self.hub.file(&self.app, &row, note, |f| f.state.status = status.into()).await?;
                } else {
                    store::update(&self.app, &row.handle, |f| f.state.status = status.into())?;
                }
            }
            if is_rest(status, false) {
                self.settle(&row.handle).await?;
            }
        }
        Ok(())
    }

    /// The thread rests: passes on a new question, or finishes a handle that has its answer.
    async fn settle(&mut self, handle: &str) -> Result<(), End> {
        let Some(row) = store::get(&self.app, handle)?.filter(|r| r.open) else { return Ok(()) };
        let answered = row.state.answer.is_some();
        if !row.owns_output() && !answered {
            return Ok(());
        }
        // Only the thread itself tells whether it needs somebody.
        let record = match &self.record {
            Some(record) => record.clone(),
            None => self.hub.thread(&self.app, &self.thread).await?,
        };
        self.record = Some(record.clone());
        if let Some((key, text)) = question(&record) {
            if row.owns_output() && row.state.ask.as_deref() != Some(&key) {
                let note = Note {
                    kind: "ask",
                    text,
                    status: "waiting".into(),
                    from: self.from(None).await,
                    ..Default::default()
                };
                let filed = self
                    .hub
                    .file(&self.app, &row, note, |f| {
                        f.state.ask = Some(key);
                        f.state.reported = false;
                    })
                    .await?;
                if filed {
                    notices::clear(&self.app, &notice_key(handle));
                }
            }
            return Ok(());
        }
        if answered && is_rest(&self.status, row.state.new_thread) {
            self.finish(&row).await?;
        }
        Ok(())
    }

    async fn finish(&self, row: &Follow) -> Result<()> {
        let Some(answer) = row.state.answer.clone() else { return Ok(()) };
        let note = Note {
            kind: "final",
            text: answer.text,
            final_: true,
            from: answer.from,
            extra: Map::from_iter([
                ("status".to_string(), "completed".into()),
                ("pull_requests".into(), json!(row.state.pull_requests)),
            ]),
            ..Default::default()
        };
        self.hub.file(&self.app, row, note, |f| f.open = false).await?;
        notices::clear(&self.app, &notice_key(&row.handle));
        Ok(())
    }

    /// Who speaks, from fields of the API only.
    async fn from(&mut self, message: Option<&Message>) -> Value {
        if self.record.is_none() {
            self.record = self.hub.thread(&self.app, &self.thread).await.ok();
        }
        let title = self.record.as_ref().map(|r| r["title"].clone()).unwrap_or_default();
        let mut from = json!({"kind": "capy_thread", "thread_id": self.thread, "title": title});
        if let Some(m) = message {
            from["author"] = json!(m.author);
            from["message_id"] = m.id.clone().into();
            if !m.sender.is_null() {
                from["sender"] = m.sender.clone();
            }
        }
        from
    }

    /// Reads the end of the thread instead of its stream, once for each reader: the stream said it is over, or does not
    /// know the cursor.
    async fn catch_up(&mut self, stale: bool) -> Result<End, End> {
        if self.reconciled {
            if stale {
                self.forget_cursors()?;
            }
            return Ok(End::Broken(None));
        }
        let items = self.hub.tail(&self.app, &self.thread, RECONCILE).await?;
        let record = self.hub.thread(&self.app, &self.thread).await?;
        self.reconciled = true;
        let items: Vec<Message> = items.iter().filter_map(Message::parse).collect();
        for row in store::open_in(&self.app, self.hub.name(), &self.thread)? {
            let at_cursor = items.iter().rposition(|m| Some(&m.id) == row.cursor.as_ref());
            let known = || items.iter().rposition(|m| row.state.seen.contains(&m.id));
            let first = at_cursor.or_else(known).map_or(0, |n| n + 1);
            for message in &items[first..] {
                // Tool entries have ids of another kind, and a new cursor must not be older than a stale one.
                let id = Some(message.id.as_str()).filter(|id| !stale && !id.is_empty() && message.source != "tool");
                self.on_message(&row.handle, id, message).await?;
            }
        }
        let status = record["status"].as_str().unwrap_or_default().to_string();
        let ended = record["archived"] == true || matches!(status.as_str(), "archived" | "done");
        if !ended {
            self.on_status(&status).await?;
            if stale {
                self.forget_cursors()?;
            }
            // The next connection is the way on. A pause keeps a stream that ends at once from being asked in a loop.
            return Ok(End::Broken(None));
        }
        self.record = Some(record);
        for row in store::open_in(&self.app, self.hub.name(), &self.thread)? {
            self.finish(&row).await?;
        }
        let left = !store::open_in(&self.app, self.hub.name(), &self.thread)?.is_empty();
        Ok(if left { End::Fatal("thread_ended") } else { End::Idle })
    }

    fn forget_cursors(&self) -> Result<()> {
        for row in store::open_in(&self.app, self.hub.name(), &self.thread)? {
            store::update(&self.app, &row.handle, |f| f.cursor = None)?;
        }
        Ok(())
    }

    /// Tells every open handle that nobody listens any more. The handles stay open: a reply or a restart follows again.
    async fn report(&self, why: &str) -> Result<()> {
        for row in store::open_in(&self.app, self.hub.name(), &self.thread)?.iter().filter(|r| !r.state.reported) {
            let handle = &row.handle;
            let note = Note {
                kind: "error",
                text: format!(
                    "crabwire cannot follow this Capy thread any more ({why}). The thread itself may go on. Read it with \
                     result(conversation=\"{handle}\")."
                ),
                status: conversations::get(&self.app, handle)?.map(|c| c.status).unwrap_or_default(),
                from: json!({"kind": "capy_thread", "thread_id": self.thread}),
                extra: Map::from_iter([("error".to_string(), why.into())]),
                ..Default::default()
            };
            if self.hub.file(&self.app, row, note, |f| f.state.reported = true).await? {
                let text = format!("crabwire stopped following Capy thread {} ({why}).", self.thread);
                notices::raise(
                    &self.app,
                    &notice_key(handle),
                    &text,
                    json!({"conversation": handle, "thread_id": self.thread}),
                );
            }
        }
        Ok(())
    }
}
