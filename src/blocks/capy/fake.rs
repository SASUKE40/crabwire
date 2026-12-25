//! A Capy server for tests.

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    response::Response,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::watch;

pub const READ: &str = "capy_rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr";
pub const SERVICE: &str = "capy_sssssssssssssssssssssssssssssssssssssssssss";
pub const OWN: &str = "capy_ooooooooooooooooooooooooooooooooooooooooooo";
pub const CAPTAIN: &str = "jam_Captain0001";

#[derive(Clone, Debug)]
pub struct Seen {
    /// `POST /threads/jam_1/message`
    pub what: String,
    pub query: String,
    pub key: String,
    pub cursor: Option<String>,
    pub media_type: String,
    pub body: Value,
}

#[derive(Default)]
pub struct Data {
    pub seen: Vec<Seen>,
    /// Answers given once instead of the usual one, by request: status, `Retry-After`, body. Status 0 drops the
    /// connection after the request took effect.
    pub once: HashMap<String, VecDeque<(u16, &'static str, Value)>>,
    /// Status and `_tag` for every request with a key.
    pub refused: HashMap<String, (u16, &'static str)>,
    pub threads: BTreeMap<String, Value>,
    pub messages: HashMap<String, Vec<Value>>,
    /// Raw stream text by thread; `None` ends the connection.
    live: HashMap<String, Vec<Option<String>>>,
    pub captains: Vec<Value>,
    pub projects: Vec<Value>,
    pub uploads: Vec<Vec<u8>>,
    ids: usize,
}

pub struct Fake {
    pub base: String,
    data: Mutex<Data>,
    changed: watch::Sender<()>,
}

fn frame(event: &str, id: Option<&str>, data: &Value) -> String {
    let id = id.map(|id| format!("id: {id}\n")).unwrap_or_default();
    format!("event: {event}\n{id}data: {data}\n\n")
}

fn entry_frame(m: &Value) -> String {
    let id = m["id"].as_str().filter(|_| m["source"] != "tool");
    frame("transcript", id, m)
}

impl Data {
    fn id(&mut self) -> String {
        self.ids += 1;
        format!("01K{:023}", self.ids)
    }
    fn push(&mut self, thread: &str, raw: Option<String>) {
        self.live.entry(thread.into()).or_default().push(raw);
    }
    fn add(&mut self, thread: &str, mut entry: Value) -> String {
        let id = self.id();
        entry["id"] = id.clone().into();
        entry["createdAt"] = format!("2026-01-01T00:00:00.{:06}Z", self.ids).into();
        self.push(thread, Some(entry_frame(&entry)));
        self.messages.entry(thread.into()).or_default().push(entry);
        id
    }
}

impl Fake {
    pub async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Arc::new(Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            data: Default::default(),
            changed: watch::channel(()).0,
        });
        {
            let mut d = fake.data();
            let repos = |r: &str| json!([{"repoFullName": r}]);
            d.projects = vec![
                json!({"id": "project_one", "name": "Webshop", "code": "WEB", "repos": repos("Acme/shop")}),
                json!({"id": "project_two", "name": "Tools", "code": "TOO", "repos": repos("acme/tools")}),
            ];
            d.captains = vec![
                json!({"id": CAPTAIN, "name": "Ada", "title": "Shop captain", "projectId": "project_one",
                       "status": "idle", "crewCount": 2, "description": "x".repeat(300),
                       "avatar": {"kind": "image", "image": "https://img.example/ada.png"}}),
                json!({"id": "jam_Captain0002", "name": "Bob", "projectId": "project_two", "status": "working"}),
                json!({"id": "jam_Captain0003", "name": "Old", "archived": true}),
            ];
        }
        fake.thread(CAPTAIN, json!({"title": "Shop captain", "status": "idle", "projectId": "project_one"}));
        fake.thread("jam_Captain0002", json!({"title": "Bob", "status": "idle", "projectId": "project_two"}));
        let router = Router::new().fallback(answer).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        fake
    }

    pub fn data(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap()
    }
    pub fn thread(&self, id: &str, mut record: Value) {
        record["id"] = id.into();
        self.data().threads.insert(id.into(), record);
    }
    pub fn set(&self, id: &str, key: &str, value: Value) {
        self.data().threads.get_mut(id).unwrap()[key] = value;
    }
    pub fn once(&self, what: &str, status: u16, retry_after: &'static str, body: Value) {
        self.data().once.entry(what.into()).or_default().push_back((status, retry_after, body));
    }
    /// Text on the open streams of a thread.
    pub fn raw(&self, thread: &str, text: &str) {
        self.data().push(thread, Some(text.into()));
        self.changed.send_replace(());
    }
    pub fn cut(&self, thread: &str) {
        self.data().push(thread, None);
        self.changed.send_replace(());
    }
    pub fn entry(&self, thread: &str, entry: Value) -> String {
        let id = self.data().add(thread, entry);
        self.changed.send_replace(());
        id
    }
    pub fn says(&self, thread: &str, text: &str) -> String {
        self.entry(thread, json!({"source": "assistant", "text": text, "authorName": "Ada"}))
    }
    pub fn status(&self, thread: &str, status: &str) {
        self.set(thread, "status", status.into());
        self.raw(thread, &frame("status", None, &json!({"threadId": thread, "status": status})));
    }
    pub fn seen(&self, what: &str) -> Vec<Seen> {
        self.data().seen.iter().filter(|s| s.what == what).cloned().collect()
    }
}

fn reply(status: u16, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn error(status: u16, tag: &str) -> Response {
    reply(status, json!({"_tag": tag, "message": format!("refused {READ} {SERVICE} {OWN}")}))
}

async fn answer(State(fake): State<Arc<Fake>>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let header = |k: &str| head.headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let bytes = to_bytes(Body::new(body), 1 << 26).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let key = header("authorization").trim_start_matches("Bearer ").to_string();
    let path = head.uri.path().to_string();
    let what = format!("{} {path}", head.method);
    let cursor = Some(header("last-event-id")).filter(|c| !c.is_empty());
    let query = head.uri.query().unwrap_or_default().to_string();
    let media_type = header("content-type");

    let mut d = fake.data();
    let seen =
        Seen { what: what.clone(), query, key: key.clone(), cursor: cursor.clone(), media_type, body: body.clone() };
    d.seen.push(seen);
    if let Some((status, tag)) = d.refused.get(&key).copied() {
        return error(status, tag);
    }
    let once = d.once.get_mut(&what).and_then(VecDeque::pop_front);
    if let Some((status, retry_after, body)) = once.clone().filter(|(status, ..)| *status != 0) {
        let mut r = reply(status, body);
        if !retry_after.is_empty() {
            r.headers_mut().insert("retry-after", retry_after.parse().unwrap());
        }
        return r;
    }
    let done = match path.trim_start_matches('/').split('/').collect::<Vec<_>>().as_slice() {
        ["upload", _] => {
            d.uploads.push(bytes.to_vec());
            reply(200, Value::Null)
        }
        _ if key.is_empty() => error(401, "capy/Unauthorized"),
        ["captains"] => reply(200, json!({"items": d.captains, "cursor": null})),
        ["captains", _, "digest"] => reply(
            200,
            json!({"path": "digest.md", "markdown": "All is well. ".repeat(400), "updatedAt": "2026-01-01T00:00:00Z"}),
        ),
        ["captains", id, "crew"] => {
            let crew: Vec<&Value> = d.threads.values().filter(|t| t["captain"]["jamId"] == *id).collect();
            reply(200, json!({"items": crew}))
        }
        ["projects"] => reply(200, json!({"items": d.projects})),
        ["files"] => {
            let target = |n: usize| json!({"url": format!("{}/upload/{n}", fake.base), "fileId": format!("file_{n}")});
            let count = body["files"].as_array().unwrap().len();
            reply(200, json!({"targets": (0..count).map(target).collect::<Vec<_>>()}))
        }
        ["threads"] if head.method == "GET" => reply(200, json!({"items": d.threads.values().collect::<Vec<_>>()})),
        ["threads"] => {
            let known = d.threads.values().find(|t| t["requestId"] == body["requestId"]).cloned();
            let thread = known.unwrap_or_else(|| {
                let id = format!("jam_New{:04}", d.threads.len());
                let record = json!({"id": id, "title": body["title"], "status": "working",
                    "projectId": body["projectId"], "requestId": body["requestId"]});
                d.threads.insert(id.clone(), record.clone());
                d.add(&id, json!({"source": "user", "text": body["message"]}));
                record
            });
            reply(201, thread)
        }
        ["threads", id, rest @ ..] => {
            let found = d.threads.values().find(|t| t["id"] == *id || t["code"] == *id).cloned();
            match (found, rest) {
                (None, _) => error(404, "capy/NotFound"),
                (Some(thread), []) => reply(200, thread),
                (_, ["messages"]) => {
                    let all = d.messages.get(*id).cloned().unwrap_or_default();
                    reply(200, json!({"items": all.iter().rev().take(100).rev().collect::<Vec<_>>()}))
                }
                (_, ["message"]) => {
                    let all = d.messages.entry(id.to_string()).or_default();
                    let same = |m: &&Value| !m["clientKey"].is_null() && m["clientKey"] == body["clientKey"];
                    match all.iter().find(same).map(|m| m["id"].clone()) {
                        Some(id) => reply(200, json!({"id": id, "deduped": true})),
                        None => {
                            let entry = json!({"source": "user", "text": body["text"], "clientKey": body["clientKey"]});
                            let status = json!({"threadId": id, "status": "working"});
                            d.threads.get_mut(*id).unwrap()["status"] = "working".into();
                            d.push(id, Some(frame("status", None, &status)));
                            let id = d.add(id, entry);
                            fake.changed.send_replace(());
                            reply(200, json!({"id": id, "deduped": false}))
                        }
                    }
                }
                (_, ["messages", _, "send-now"]) => reply(200, json!({"promoted": false})),
                (_, ["attachments", "gone", _]) => error(404, "capy/NotFound"),
                (_, ["attachments", file, "download"]) => {
                    reply(200, json!({"url": format!("https://files.example/{file}"), "expiresAt": "2026-01-02"}))
                }
                (Some(thread), ["stream"]) => stream(&fake, &d, id, &thread["status"], cursor),
                _ => error(404, "capy/NotFound"),
            }
        }
        _ => error(404, "capy/NotFound"),
    };
    match once {
        // Accepted, but the answer never arrives whole.
        Some(_) => Response::builder().status(200).header("content-length", "10").body(broken()).unwrap(),
        None => done,
    }
}

fn broken() -> Body {
    let parts = [Ok(Bytes::from("{")), Err(std::io::Error::other("cut"))];
    Body::from_stream(futures::stream::iter(parts))
}

/// First the status, then what is newer than the cursor, then what comes.
fn stream(fake: &Arc<Fake>, d: &Data, id: &str, status: &Value, cursor: Option<String>) -> Response {
    let mut first = frame("status", None, &json!({"threadId": id, "status": status}));
    for m in d.messages.get(id).into_iter().flatten() {
        if cursor.as_deref().is_none_or(|c| m["id"].as_str() > Some(c)) {
            first += &entry_frame(m);
        }
    }
    let next = d.live.get(id).map_or(0, Vec::len);
    let state = (fake.clone(), fake.changed.subscribe(), id.to_string(), next, Some(first));
    let body = futures::stream::unfold(state, |(fake, mut changed, id, mut next, first)| async move {
        if let Some(first) = first {
            return Some((Ok::<_, std::io::Error>(Bytes::from(first)), (fake, changed, id, next, None)));
        }
        loop {
            let found = fake.data().live.get(&id).and_then(|l| l.get(next)).cloned();
            next += usize::from(found.is_some());
            match found {
                Some(Some(text)) => return Some((Ok(text.into()), (fake, changed, id, next, None))),
                Some(None) => return None,
                None => changed.changed().await.ok()?,
            }
        }
    });
    Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(body)).unwrap()
}
