//! Inbox over plain HTTP: long poll and server-sent events (docs/spec/20-http-auth.md section 11). Neither moves a
//! reading position.

use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event as Bus,
    core::{
        access, conversations, inbox,
        messaging::{Channel, Reading, State as Presence},
    },
    http::guard::Bearer,
    types::{AuthKind, Caller},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderName, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{self, Event},
    },
    routing::get,
};
use futures::{Stream, stream};
use serde_json::{Value, json};
use std::{collections::HashMap, collections::VecDeque, convert::Infallible, time::Duration};
use tokio::{
    sync::broadcast::{
        Receiver,
        error::{RecvError, TryRecvError},
    },
    time::Instant,
};

const POLL_ITEMS: u32 = 100;
const HEARTBEAT: Duration = Duration::from_secs(15);
const CHANNEL_AGENT: &str = "claude-code";

type Params = HashMap<String, String>;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/inbox/poll", get(poll)).route("/inbox/events", get(events))
}

async fn poll(
    State(app): State<SharedApp>,
    Bearer(who): Bearer,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> Result<Response> {
    let body = long_poll(&app, reader(who, &params)?, &params, &headers).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

async fn events(
    State(app): State<SharedApp>,
    Bearer(who): Bearer,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> Result<Response> {
    let token = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.split_once(' '));
    let token = token.map(|(_, t)| t.trim().to_string());
    let feed = Feed::open(&app, reader(who, &params)?, &params, &headers, token)?;
    let extra = [(header::CACHE_CONTROL, "no-store"), (HeaderName::from_static("x-accel-buffering"), "no")];
    Ok((extra, Sse::new(feed.stream())).into_response())
}

/// The caller as a reader of its own mailbox.
fn reader(mut who: Caller, params: &Params) -> Result<Caller> {
    if who.auth == AuthKind::Companion || params.get("agent").is_some_and(|a| *a != who.agent) {
        return Err(Error::forbidden("This key reads only its own inbox."));
    }
    if who.auth == AuthKind::InboxKey {
        who.limits.scopes = None;
        return Ok(who);
    }
    if who.limits.tools.as_ref().is_some_and(|t| !t.iter().any(|t| t == "inbox")) {
        return Err(Error::forbidden("This key does not read the inbox."));
    }
    Ok(who)
}

fn cursor(text: &str) -> Option<i64> {
    let plain = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    text.parse().ok().filter(|_| plain)
}

/// `after`, else `Last-Event-ID`, else the newest item. A cursor beyond the newest item counts as the newest.
fn start(app: &SharedApp, who: &Caller, params: &Params, headers: &HeaderMap) -> Result<i64> {
    let newest = inbox::latest(app, &who.agent)?;
    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok());
    let given = params.get("after").map(String::as_str).or(last).and_then(cursor);
    Ok(given.map_or(newest, |c| c.min(newest)))
}

async fn long_poll(app: &SharedApp, who: Caller, params: &Params, headers: &HeaderMap) -> Result<Value> {
    let seconds = params.get("timeout").and_then(|t| t.trim().parse::<f64>().ok()).filter(|t| !t.is_nan());
    let deadline = Instant::now() + Duration::from_secs_f64(seconds.unwrap_or(25.0).clamp(0.0, 55.0));
    let conversation = params.get("conversation").map(String::as_str);
    let mut news = app.bus.subscribe();
    let _reading = Presence::reading(app, &who.agent);
    let after = start(app, &who, params, headers)?;
    loop {
        if let Some(handle) = conversation
            && conversations::readable(app, &who, handle)?.status == "cancelled"
        {
            return Ok(json!({"items": [], "cursor": after, "timed_out": false, "handle_status": "cancelled"}));
        }
        let items = inbox::push_view(app, &who, after, POLL_ITEMS, conversation, false)?;
        if let Some(last) = items.last().and_then(|i| i["cursor"].as_i64()) {
            for c in items.iter().filter_map(|i| i["cursor"].as_i64()) {
                inbox::receipt(app, c, "poll");
            }
            return Ok(json!({"items": items, "cursor": last, "timed_out": false}));
        }
        let over = json!({"items": [], "cursor": after, "timed_out": true});
        loop {
            match tokio::time::timeout_at(deadline, news.recv()).await {
                Ok(Ok(Bus::Item { owner, .. })) if owner == who.agent => break,
                Ok(Ok(Bus::Conversation { handle })) if Some(handle.as_str()) == conversation => break,
                Ok(Err(RecvError::Lagged(_))) => break,
                Ok(Ok(Bus::Access { agent })) if agent == who.agent => return Ok(over),
                Ok(Ok(_)) => {}
                Ok(Err(RecvError::Closed)) | Err(_) => return Ok(over),
            }
        }
    }
}

/// One open event stream.
struct Feed {
    app: SharedApp,
    who: Caller,
    /// Checked again while the stream is open, so that a revoked key stops receiving.
    token: Option<String>,
    news: Receiver<Bus>,
    cursor: i64,
    /// Cursor of the last item that went out.
    sent: i64,
    /// Items read from the store and not sent yet.
    ready: VecDeque<Value>,
    greeted: bool,
    /// Something may have been stored since the last look.
    stale: bool,
    beat: Instant,
    pause: Duration,
    channel: Option<Channel>,
    _reading: Reading,
}

impl Feed {
    fn open(
        app: &SharedApp,
        mut who: Caller,
        params: &Params,
        headers: &HeaderMap,
        token: Option<String>,
    ) -> Result<Self> {
        let news = app.bus.subscribe();
        let resumes = params.get("after").is_some_and(|a| cursor(a).is_some());
        let live = params.get("channel").is_some_and(|c| c == CHANNEL_AGENT);
        let leased = live && resumes && who.agent == CHANNEL_AGENT && who.auth == AuthKind::Connect;
        let channel = leased.then(|| Presence::channel(app, &who.agent, who.project.as_deref()));
        if leased {
            limit_to_project(&mut who);
        }
        let cursor = start(app, &who, params, headers)?;
        Ok(Self {
            cursor,
            sent: cursor,
            _reading: Presence::reading(app, &who.agent),
            app: app.clone(),
            who,
            token,
            news,
            ready: VecDeque::new(),
            greeted: false,
            stale: true,
            beat: Instant::now() + HEARTBEAT,
            pause: HEARTBEAT,
            channel,
        })
    }

    fn stream(self) -> impl Stream<Item = std::result::Result<Event, Infallible>> {
        stream::unfold(self, |mut feed| async move { feed.next().await.map(|e| (Ok(e), feed)) })
    }

    /// The next frame, or `None` when the stream must end.
    async fn next(&mut self) -> Option<Event> {
        if !self.greeted {
            self.greeted = true;
            let data = json!({"cursor": self.cursor, "agent": self.who.agent});
            return Some(Event::default().retry(Duration::from_secs(3)).event("ready").data(data.to_string()));
        }
        loop {
            // A revoked key must not get what was read before, so news comes first.
            loop {
                match self.news.try_recv() {
                    Ok(news) => self.heed(Ok(news))?,
                    Err(TryRecvError::Lagged(n)) => self.heed(Err(RecvError::Lagged(n)))?,
                    Err(TryRecvError::Closed) => return None,
                    Err(TryRecvError::Empty) => break,
                }
            }
            if let Some(item) = self.ready.pop_front() {
                let cursor = item["cursor"].as_i64()?;
                self.sent = cursor;
                inbox::receipt(&self.app, cursor, "sse");
                self.beat = Instant::now() + self.pause;
                return Some(Event::default().id(cursor.to_string()).event("item").data(item.to_string()));
            }
            if self.stale {
                self.read().inspect_err(|e| tracing::warn!("inbox stream ended: {e}")).ok()?;
                continue;
            }
            match tokio::time::timeout_at(self.beat, self.news.recv()).await {
                Ok(news) => self.heed(news)?,
                Err(_) => {
                    self.recheck()?;
                    self.beat = Instant::now() + self.pause;
                    return Some(sse::Event::default().event("heartbeat").data("{}"));
                }
            }
        }
    }

    /// `None` when the stream must end.
    fn heed(&mut self, news: std::result::Result<Bus, RecvError>) -> Option<()> {
        match news {
            Ok(Bus::Item { owner, .. }) => self.stale |= owner == self.who.agent,
            Ok(Bus::Access { agent }) if agent == self.who.agent => self.recheck()?,
            Err(RecvError::Lagged(_)) => {
                self.recheck()?;
                self.stale = true;
            }
            Ok(Bus::Reload) | Err(RecvError::Closed) => return None,
            Ok(_) => {}
        }
        Some(())
    }

    fn read(&mut self) -> Result<()> {
        let items = inbox::push_view(&self.app, &self.who, self.cursor, POLL_ITEMS, None, true)?;
        self.stale = items.len() == POLL_ITEMS as usize;
        if let Some(last) = items.last().and_then(|i| i["cursor"].as_i64()) {
            self.cursor = last;
        }
        self.ready = items.into();
        Ok(())
    }

    /// `None` when the credential no longer reads this inbox.
    fn recheck(&mut self) -> Option<()> {
        let Some(token) = &self.token else { return Some(()) };
        let now = match access::authenticate(&self.app, token) {
            Ok(found) => found?,
            Err(e) => {
                tracing::warn!("credential of an inbox stream not checked: {e}");
                return None;
            }
        };
        let own = HashMap::from([("agent".to_string(), self.who.agent.clone())]);
        let project = self.who.project.take();
        let scopes = self.who.limits.scopes.take();
        self.who = reader(now, &own).ok()?;
        if self.channel.is_some() {
            if self.who.project != project {
                return None;
            }
            limit_to_project(&mut self.who);
        }
        if self.who.limits.scopes != scopes {
            // What was read under the old scopes is chosen again.
            self.ready.clear();
            self.cursor = self.sent;
            self.stale = true;
        }
        Some(())
    }
}

/// A live channel carries only the items of its key's project, or the general ones.
fn limit_to_project(who: &mut Caller) {
    who.limits.scopes = Some(vec![who.project.as_ref().map_or("general".into(), |p| format!("project:{p}"))]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        config::test_config,
        core::{inbox::NewItem, projects},
    };
    use futures::StreamExt;

    fn app() -> SharedApp {
        App::for_tests(test_config(json!({})))
    }
    fn caller(agent: &str) -> Caller {
        Caller { agent: agent.into(), auth: AuthKind::Key, owner: false, ..Caller::system("mcp") }
    }
    fn params(list: &[(&str, &str)]) -> Params {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn push(app: &SharedApp, owner: &str, kind: &str, project: Option<&str>) -> i64 {
        let body = json!({"text": "hi", "trust": "owner"}).as_object().cloned().unwrap();
        let item = NewItem {
            owner: owner.into(),
            destination: "mailbox".into(),
            kind: kind.into(),
            project: project.map(Into::into),
            body,
            ..Default::default()
        };
        inbox::push(app, item).unwrap()
    }
    async fn frame(s: &mut (impl Stream<Item = std::result::Result<Event, Infallible>> + Unpin)) -> String {
        // An event has no public text form, so it goes through a response body.
        let event = s.next().await.unwrap().unwrap();
        let one = Sse::new(stream::iter([Ok::<_, Infallible>(event)])).into_response();
        String::from_utf8(axum::body::to_bytes(one.into_body(), 100_000).await.unwrap().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn poll_returns_new_items_and_leaves_positions_alone() {
        let app = app();
        push(&app, "codex", "message", None);
        let none = HeaderMap::new();
        let got = long_poll(&app, caller("codex"), &params(&[("timeout", "0")]), &none).await.unwrap();
        assert_eq!(got, json!({"items": [], "cursor": 1, "timed_out": true}), "without a cursor only news counts");
        let got = long_poll(&app, caller("codex"), &params(&[("after", "0")]), &none).await.unwrap();
        assert_eq!((got["items"].as_array().unwrap().len(), &got["cursor"]), (1, &json!(1)));
        assert_eq!(inbox::unread(&app, "codex").unwrap(), 1);

        let headers = HeaderMap::from_iter([(HeaderName::from_static("last-event-id"), "1".parse().unwrap())]);
        let waiting = {
            let app = app.clone();
            tokio::spawn(async move { long_poll(&app, caller("codex"), &params(&[]), &headers).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        push(&app, "claude", "message", None);
        let mine = push(&app, "codex", "message", None);
        assert_eq!(waiting.await.unwrap().unwrap()["cursor"], mine);
    }

    #[test]
    fn a_key_reads_only_its_own_inbox() {
        assert!(reader(caller("codex"), &params(&[("agent", "codex")])).is_ok());
        assert_eq!(reader(caller("codex"), &params(&[("agent", "claude")])).unwrap_err().code, "forbidden");
        let mut limited = caller("codex");
        limited.limits.tools = Some(vec!["send".into()]);
        assert_eq!(reader(limited.clone(), &params(&[])).unwrap_err().status, 403);
        let key = Caller { auth: AuthKind::InboxKey, ..limited };
        assert!(reader(key, &params(&[])).is_ok());
    }

    #[tokio::test]
    async fn stream_frames() {
        let app = app();
        let feed = Feed::open(&app, caller("codex"), &params(&[("after", "nonsense")]), &HeaderMap::new(), None);
        let mut s = Box::pin(feed.unwrap().stream());
        assert_eq!(frame(&mut s).await, "retry: 3000\nevent: ready\ndata: {\"cursor\":0,\"agent\":\"codex\"}\n\n");
        push(&app, "codex", "context", None);
        push(&app, "claude", "message", None);
        push(&app, "codex", "watch_digest", None);
        let cursor = push(&app, "codex", "message", None);
        let text = frame(&mut s).await;
        assert!(text.starts_with(&format!("id: {cursor}\nevent: item\ndata: {{\"cursor\":{cursor},")), "{text}");
        assert_eq!(inbox::unread(&app, "codex").unwrap(), 3);
        app.bus.emit(Bus::Reload);
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn quiet_streams_beat_and_revoked_ones_end() {
        let app = app();
        let open = |token| {
            let feed = Feed::open(&app, caller("codex"), &params(&[]), &HeaderMap::new(), token).unwrap();
            let pause = Duration::from_millis(20);
            Feed { pause, beat: Instant::now() + pause, ..feed }.stream()
        };
        let mut s = Box::pin(open(None));
        frame(&mut s).await;
        for _ in 0..2 {
            assert_eq!(frame(&mut s).await, "event: heartbeat\ndata: {}\n\n");
        }
        let mut revoked = Box::pin(open(Some("crabwire_gone".into())));
        frame(&mut revoked).await;
        app.bus.emit(Bus::Access { agent: "codex".into() });
        assert!(revoked.next().await.is_none());
    }

    #[tokio::test]
    async fn a_backlog_ends_with_the_access() {
        let app = app();
        push(&app, "codex", "message", None);
        let feed = Feed::open(&app, caller("codex"), &params(&[("after", "0")]), &HeaderMap::new(), None).unwrap();
        let mut s = Box::pin(Feed { token: Some("crabwire_gone".into()), ..feed }.stream());
        frame(&mut s).await;
        app.bus.emit(Bus::Access { agent: "codex".into() });
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn narrower_scopes_apply_to_what_was_read_already() {
        let app = app();
        push(&app, "codex", "message", None);
        push(&app, "codex", "message", None);
        let atlas = push(&app, "codex", "message", Some("atlas"));
        let feed = Feed::open(&app, caller("codex"), &params(&[("after", "0")]), &HeaderMap::new(), None).unwrap();
        let mut s = Box::pin(Feed { token: Some("codex-key-0123456789-0123456789".into()), ..feed }.stream());
        frame(&mut s).await;
        assert!(frame(&mut s).await.starts_with("id: 1\n"));
        projects::create(&app, &Caller::system("console"), "atlas", "Atlas", "", json!({}), false).unwrap();
        let scopes = json!({"scopes": ["project:atlas"]});
        access::change(&app, &Caller::system("console"), "codex", scopes.as_object().unwrap()).unwrap();
        assert!(frame(&mut s).await.starts_with(&format!("id: {atlas}\n")));
    }

    #[tokio::test]
    async fn what_a_stream_leaves_out_does_not_count_as_read() {
        let app = app();
        for _ in 0..=POLL_ITEMS {
            let body = json!({"text": "hi", "trust": "external"}).as_object().cloned().unwrap();
            let (owner, kind) = ("codex".into(), "context".into());
            inbox::push(&app, NewItem { owner, kind, body, ..Default::default() }).unwrap();
        }
        let cursor = push(&app, "codex", "message", None);
        let feed = Feed::open(&app, caller("codex"), &params(&[("after", "0")]), &HeaderMap::new(), None);
        let mut s = Box::pin(feed.unwrap().stream());
        frame(&mut s).await;
        assert!(frame(&mut s).await.starts_with(&format!("id: {cursor}\n")));
        assert!(!access::in_third_party_window(&app, "codex"));
    }

    #[tokio::test]
    async fn a_channel_carries_one_project() {
        let app = app();
        let paired = Caller { auth: AuthKind::Connect, project: Some("atlas".into()), ..caller(CHANNEL_AGENT) };
        let query = params(&[("after", "0"), ("channel", CHANNEL_AGENT)]);
        push(&app, CHANNEL_AGENT, "message", None);
        let mine = push(&app, CHANNEL_AGENT, "message", Some("atlas"));
        let feed = Feed::open(&app, paired.clone(), &query, &HeaderMap::new(), None).unwrap();
        assert!(feed.channel.is_some());
        let mut s = Box::pin(feed.stream());
        frame(&mut s).await;
        assert!(frame(&mut s).await.starts_with(&format!("id: {mine}\n")));

        let static_key = Caller { auth: AuthKind::Key, ..paired };
        assert!(Feed::open(&app, static_key, &query, &HeaderMap::new(), None).unwrap().channel.is_none());
    }
}
