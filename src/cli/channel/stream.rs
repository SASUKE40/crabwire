//! Follows the inbox stream and hands every item to Claude Code (sections B5 and B7).

use super::{
    Channel,
    config::PAIRED_AGENT,
    cursor::{self, Cursor, mailbox_hash},
    log,
    reply::replyable,
};
use crate::companion::client::{
    api::is_event_stream,
    problems::Backoff,
    sse::{Frame, Parser},
};
use reqwest::{Response, StatusCode, header};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::AsyncWrite;

const ANSWER_LIMIT: Duration = Duration::from_secs(15);

/// The mailbox once it is known.
struct Mailbox {
    agent: String,
    hash: String,
    cursor: Cursor,
}

/// Why a connection ended.
enum Ended {
    /// The start position is known now; connect again at once.
    Ready,
    Failed(&'static str),
}

impl<W: AsyncWrite + Unpin + Send> Channel<W> {
    /// Reconnects forever, waiting 1, 2, 4 ... 60 s.
    pub async fn follow(&self) {
        let mut mailbox = self.settings.agent.as_deref().map(|agent| self.mailbox(agent));
        let mut backoff = Backoff::new(60.0);
        loop {
            match self.connection(&mut mailbox, &mut backoff).await {
                Ended::Ready => continue,
                Ended::Failed(reason) => log(reason),
            }
            tokio::time::sleep(self.pace.secs(backoff.wait())).await;
        }
    }

    fn mailbox(&self, agent: &str) -> Mailbox {
        let hash = mailbox_hash(&self.settings.url, agent);
        Mailbox { agent: agent.into(), cursor: Cursor::open(&self.settings.state, &hash), hash }
    }

    async fn connection(&self, mailbox: &mut Option<Mailbox>, backoff: &mut Backoff) -> Ended {
        if let Some(mailbox) = mailbox {
            mailbox.cursor.refresh();
        }
        let after = mailbox.as_ref().and_then(|m| m.cursor.position());
        let mut stream = match self.open(mailbox.as_ref().map(|m| m.agent.as_str()), after).await {
            Ok(stream) => stream,
            Err(reason) => return Ended::Failed(reason),
        };
        let mut parser = Parser::default();
        loop {
            let Ok(Some(chunk)) = stream.chunk().await else {
                return Ended::Failed("The connection ended; reconnecting.");
            };
            let Ok(frames) = parser.feed(&chunk) else { return Ended::Failed("crabwire sent an oversized event.") };
            for frame in frames.iter().filter(|f| f.data.is_some()) {
                if after.is_none() {
                    return match self.start(mailbox, frame) {
                        Some(()) => Ended::Ready,
                        None => Ended::Failed("crabwire did not say where to start; reconnecting."),
                    };
                }
                let Some(mailbox) = mailbox else { return Ended::Failed("The mailbox is not known; reconnecting.") };
                if let Err(reason) = self.accept(mailbox, frame, backoff).await {
                    return Ended::Failed(reason);
                }
            }
        }
    }

    async fn open(&self, agent: Option<&str>, after: Option<i64>) -> Result<Response, &'static str> {
        let mut query: Vec<(&str, String)> = vec![];
        query.extend(agent.map(|agent| ("agent", agent.to_string())));
        query.extend(after.map(|after| ("after", after.to_string())));
        if self.settings.paired {
            query.push(("channel", PAIRED_AGENT.to_string()));
        }
        let request = self.http.get(format!("{}/inbox/events", self.settings.url)).query(&query);
        let request = request.bearer_auth(&self.settings.key).header(header::ACCEPT, "text/event-stream").send();
        let response = tokio::time::timeout(ANSWER_LIMIT, request).await.map_err(|_| "crabwire did not answer.")?;
        let response = response.map_err(|_| "crabwire cannot be reached.")?;
        match response.status() {
            StatusCode::OK if is_event_stream(&response) => Ok(response),
            StatusCode::UNAUTHORIZED => Err("crabwire rejected the key. Pair again with `crabwire channel-pair`."),
            StatusCode::FORBIDDEN => Err("The key may not read this inbox."),
            _ => Err("crabwire sent an unexpected answer."),
        }
    }

    /// The first frame of a stream without a start position names the mailbox and its head.
    fn start(&self, mailbox: &mut Option<Mailbox>, frame: &Frame) -> Option<()> {
        let (agent, data) = ready(frame, mailbox.as_ref())?;
        let head = cursor::from_json(&data["cursor"])?;
        let mailbox = mailbox.get_or_insert_with(|| self.mailbox(&agent));
        if mailbox.cursor.position().is_none() {
            let unread = cursor::from_json(&data["unread_cursor"]).filter(|c| *c <= head && !mailbox.cursor.lost);
            mailbox.cursor.advance(unread.unwrap_or(head));
        }
        Some(())
    }

    async fn accept(&self, mailbox: &mut Mailbox, frame: &Frame, backoff: &mut Backoff) -> Result<(), &'static str> {
        match frame.event.as_deref() {
            Some("ready") if ready(frame, Some(mailbox)).is_none() => {
                Err("crabwire opened another mailbox; reconnecting.")
            }
            Some("heartbeat") => {
                backoff.reset();
                Ok(())
            }
            Some("item") => {
                self.item(mailbox, frame).await?;
                backoff.reset();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The position moves only after the notification is out, so a crash repeats an item and never loses one.
    async fn item(&self, mailbox: &mut Mailbox, frame: &Frame) -> Result<(), &'static str> {
        const INVALID: &str = "crabwire sent an invalid item; reconnecting.";
        let at = frame.id.as_deref().and_then(cursor::parse).ok_or(INVALID)?;
        let item: Value = serde_json::from_str(frame.data.as_deref().unwrap_or_default()).map_err(|_| INVALID)?;
        if item["owner"] != mailbox.agent.as_str() {
            return Err(INVALID);
        }
        if mailbox.cursor.position().is_some_and(|position| at <= position) {
            return Ok(());
        }
        let can_reply = self.settings.paired && replyable(&item);
        if can_reply {
            self.replies.remember(item["handle"].as_str().unwrap_or_default());
        }
        let message = notification(&item, at, &mailbox.hash, can_reply);
        self.out.send(&message).await.map_err(|_| "Claude Code closed the channel.")?;
        let intact = mailbox.cursor.refresh();
        mailbox.cursor.advance(at);
        if intact { Ok(()) } else { Err("The saved position was damaged; reconnecting.") }
    }
}

/// `(agent, data)` of a `ready` frame for the expected mailbox.
fn ready(frame: &Frame, expected: Option<&Mailbox>) -> Option<(String, Value)> {
    let data: Value = serde_json::from_str(frame.data.as_deref()?).ok()?;
    let agent = data["agent"].as_str().filter(|a| !a.is_empty())?.to_string();
    let matches = frame.event.as_deref() == Some("ready") && expected.is_none_or(|m| m.agent == agent);
    matches.then_some((agent, data))
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn notification(item: &Value, at: i64, hash: &str, can_reply: bool) -> Value {
    let status = text(&item["status"]);
    let handle = text(&item["handle"]).unwrap_or_default();
    let body = text(&item["text"]).or_else(|| status.as_ref().map(|s| format!("Thread status: {s}")));
    let mut content = body.unwrap_or_default();
    let requests = item["pull_requests"].as_array().into_iter().flatten();
    let links: Vec<String> = requests.filter_map(|p| text(p).or_else(|| text(&p["url"]))).collect();
    if !links.is_empty() {
        content += "\n\nPull requests:";
        links.iter().for_each(|link| content += &format!("\n- {link}"));
    }
    if can_reply {
        content += &format!(
            "\n\n---\nAnswer with this channel's `reply` tool and handle `{handle}`. Shared memory is in `memory_search` \
             and `memory_write`."
        );
    }
    let mut meta = json!({
        "kind": text(&item["kind"]).unwrap_or_default(),
        "handle": handle,
        "agent": text(&item["owner"]).unwrap_or_default(),
        "cursor": at.to_string(),
        "event_id": format!("{hash}:{at}"),
    });
    for (key, value) in [("thread_id", text(&item["thread_id"])), ("status", status)] {
        if let Some(value) = value {
            meta[key] = json!(value);
        }
    }
    json!({"jsonrpc": "2.0", "method": "notifications/claude/channel", "params": {"content": content, "meta": meta}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(item: Value, can_reply: bool) -> Value {
        notification(&item, 42, "ab", can_reply)["params"].take()
    }

    #[test]
    fn payloads() {
        let item = json!({"kind": "message", "handle": "h_1", "owner": "claude-code", "text": "Please check."});
        assert_eq!(
            params(item.clone(), false),
            json!({"content": "Please check.", "meta": {"kind": "message", "handle": "h_1", "agent": "claude-code",
                   "cursor": "42", "event_id": "ab:42"}})
        );
        let hinted = params(item, true)["content"].as_str().unwrap().to_string();
        assert!(hinted.starts_with("Please check.\n\n---\n") && hinted.contains("`reply`") && hinted.contains("h_1"));

        let report = params(
            json!({"kind": "capy_event", "handle": "h_2", "owner": "claude-code", "text": "", "status": "idle", "thread_id": 7,
                   "pull_requests": ["https://a/1", {"url": "https://a/2"}]}),
            false,
        );
        assert_eq!(report["content"], "Thread status: idle\n\nPull requests:\n- https://a/1\n- https://a/2");
        assert_eq!((&report["meta"]["thread_id"], &report["meta"]["status"]), (&json!("7"), &json!("idle")));
        assert_eq!(params(json!({"kind": "message", "thread_id": null}), false)["content"], "");
    }
}
