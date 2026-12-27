//! Both services played by one small server that keeps pages and files in memory.

use super::*;
use crate::{app::App, config::test_config, core::memory};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State as Shared},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://crab.example";

#[derive(Default)]
struct World {
    /// Id, parent, title, content, and whether it is in the bin.
    things: Vec<(String, String, String, String, bool)>,
    token: usize,
    writes: usize,
    /// Refuses any page whose text has this word.
    dislikes: Option<String>,
    refresh_ends: bool,
}

type Fake = Arc<Mutex<World>>;

impl World {
    fn add(&mut self, parent: &str, title: &str, text: &str) -> String {
        self.writes += 1;
        let id = format!("{:032x}", self.things.len() + 0xa000);
        self.things.push((id.clone(), parent.into(), title.into(), text.into(), false));
        id
    }
    fn find(&mut self, id: &str) -> Option<&mut (String, String, String, String, bool)> {
        self.things.iter_mut().find(|t| t.0 == id && !t.4)
    }
    /// `parent / title: text` of all that is there.
    fn shown(&self) -> Vec<String> {
        let name = |id: &str| self.things.iter().find(|t| t.0 == id).map_or("", |t| &t.2).to_string();
        let live = self.things.iter().filter(|t| !t.4);
        live.map(|t| format!("{} / {}: {}", name(&t.1), t.2, t.3)).collect()
    }
    fn signed_in(&self, headers: &HeaderMap) -> bool {
        headers.get("authorization").is_some_and(|v| v == &format!("Bearer t{}", self.token))
    }
}

async fn token(Shared(world): Shared<Fake>, body: String) -> Response {
    let mut world = world.lock().unwrap();
    assert!(!body.contains("refresh_token") || body.contains("refresh_token=r"), "{body}");
    if world.refresh_ends && body.contains("grant_type=refresh_token") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant"}))).into_response();
    }
    if body.contains("client_secret=wrong") {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "invalid_client"}))).into_response();
    }
    world.token += 1;
    let n = world.token;
    Json(json!({"access_token": format!("t{n}"), "refresh_token": format!("r{n}"), "expires_in": 3600})).into_response()
}

async fn mcp(Shared(world): Shared<Fake>, headers: HeaderMap, Json(m): Json<Value>) -> Response {
    let mut world = world.lock().unwrap();
    if !world.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let answer = |result: Value| json!({"jsonrpc": "2.0", "id": m["id"], "result": result});
    match m["method"].as_str().unwrap() {
        "initialize" => {
            ([("mcp-session-id", "s1")], Json(answer(json!({"protocolVersion": "2025-06-18"})))).into_response()
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        _ => {
            assert_eq!(headers["mcp-session-id"], "s1");
            let a = &m["params"]["arguments"];
            let result = match m["params"]["name"].as_str().unwrap() {
                "notion-create-pages" => {
                    let page = &a["pages"][0];
                    let (title, text) =
                        (page["properties"]["title"].as_str().unwrap(), page["content"].as_str().unwrap());
                    let parent = a["parent"]["page_id"].as_str().unwrap_or_default();
                    if world.dislikes.as_ref().is_some_and(|word| text.contains(word)) {
                        Err("Invalid content")
                    } else if !parent.is_empty() && world.find(parent).is_none() {
                        Err("Could not find page with that ID")
                    } else {
                        let id = world.add(parent, title, text);
                        Ok(json!({"pages": [{"id": id, "url": format!("https://www.notion.so/{id}")}]}))
                    }
                }
                "notion-update-page" => {
                    world.writes += 1;
                    match world.find(a["page_id"].as_str().unwrap()) {
                        None => Err("Could not find page with that ID"),
                        Some(page) => {
                            if a["command"] == "replace_content" {
                                page.3 = a["new_str"].as_str().unwrap().into();
                            } else {
                                page.2 = a["properties"]["title"].as_str().unwrap().into();
                            }
                            Ok(json!({"page_id": a["page_id"]}))
                        }
                    }
                }
                other => panic!("{other}"),
            };
            let text = result.as_ref().map_or_else(|e| e.to_string(), Value::to_string);
            let result = json!({"isError": result.is_err(), "content": [{"type": "text", "text": text}]});
            ([("content-type", "text/event-stream")], format!("event: message\ndata: {}\n\n", answer(result)))
                .into_response()
        }
    }
}

async fn files(
    Shared(world): Shared<Fake>,
    method: Method,
    path: Option<Path<String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut world = world.lock().unwrap();
    if !world.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let body = String::from_utf8_lossy(&body).to_string();
    let kind = headers.get("content-type").map_or("", |v| v.to_str().unwrap());
    let (about, text): (Value, Option<String>) = match kind.strip_prefix("multipart/related; boundary=") {
        Some(edge) => {
            let parts: Vec<&str> = body.split(&format!("--{edge}")).collect();
            let inner = |i: usize| parts[i].split_once("\r\n\r\n").unwrap().1.strip_suffix("\r\n").unwrap().to_string();
            assert_eq!(parts[3], "--\r\n");
            (serde_json::from_str(&inner(1)).unwrap(), Some(inner(2)))
        }
        None => (serde_json::from_str(&body).unwrap_or_default(), None),
    };
    let Some(Path(id)) = path else {
        let parent = about["parents"][0].as_str().unwrap_or_default();
        let id = world.add(parent, about["name"].as_str().unwrap(), text.as_deref().unwrap_or("folder"));
        return Json(json!({"id": id, "webViewLink": format!("https://drive.google.com/{id}")})).into_response();
    };
    world.writes += usize::from(method != Method::GET);
    let Some(file) = world.find(&id) else { return StatusCode::NOT_FOUND.into_response() };
    if let Some(name) = about["name"].as_str() {
        file.2 = name.into();
    }
    if let Some(text) = text {
        file.3 = text;
    }
    file.4 = about["trashed"] == true;
    Json(json!({"id": id, "trashed": file.4})).into_response()
}

async fn world(app: &SharedApp) -> Fake {
    let world = Fake::default();
    let routes = Router::new()
        .route("/register", post(|| async { (StatusCode::CREATED, Json(json!({"client_id": "c1"}))) }))
        .route("/token", post(token))
        .route("/mcp", post(mcp))
        .route("/drive/v3/files", post(files))
        .route("/upload/drive/v3/files", post(files))
        .route("/upload/drive/v3/files/{id}", any(files))
        .route("/drive/v3/files/{id}", get(files).patch(files))
        .with_state(world.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *app.memory.fake_cloud.lock().unwrap() = Some(format!("http://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    world
}

async fn write(app: &SharedApp, scope: &str, key: &str, title: &str, body: &str) {
    let who = access::owner_session("session:test");
    let args = json!({"scope": scope, "namespace": "facts", "key": key, "title": title, "body": body, "confirm_general": true});
    memory::call(app, &who, "memory_write", args).await.unwrap();
}

/// Signs in the way a browser would and waits for the first copy.
async fn connect(app: &SharedApp, service: Service, client: Option<Client>) -> Result<Service> {
    let who = access::owner_session("session:test");
    let url = begin(app, &who, service, BASE, client).await?;
    let url = url::Url::parse(&url).unwrap();
    let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(query["redirect_uri"], "https://crab.example/api/memory/cloud/callback");
    assert!(finish(app, &who, "another", Some("code")).await.is_err());
    let service = finish(app, &who, &query["state"], Some("code")).await?;
    assert!(finish(app, &who, &query["state"], Some("code")).await.is_err(), "a state counts once");
    assert!(run(app, service).await);
    Ok(service)
}

fn state(app: &SharedApp, service: Service) -> State {
    app.store.with(|c| load(c, service)).unwrap()
}

fn google() -> Client {
    Client { id: "id".into(), secret: Some("fine".into()) }
}

#[tokio::test]
async fn notion_gets_one_page_per_note() {
    let app = App::for_tests(test_config(json!({})));
    let world = world(&app).await;
    write(&app, "general", "tea", "Tea", "Green, no sugar.").await;
    connect(&app, Service::Notion, None).await.unwrap();
    let shown = || world.lock().unwrap().shown();
    assert_eq!(shown(), [" / Crabwire: ", "Crabwire / General: ", "General / Tea: Green, no sugar."]);

    // Signed in again, but to another account: everything goes there too.
    let first = std::mem::take(&mut world.lock().unwrap().things);
    connect(&app, Service::Notion, None).await.unwrap();
    assert_eq!(shown().len(), first.len());

    // Nothing new, nothing sent.
    let writes = world.lock().unwrap().writes;
    assert!(run(&app, Service::Notion).await);
    assert_eq!(world.lock().unwrap().writes, writes);

    write(&app, "general", "tea", "Tea", "Black.").await;
    write(&app, "agent:muse", "own", "Own", "Mine.").await;
    assert!(run(&app, Service::Notion).await);
    assert_eq!(shown()[2..], ["General / Tea: Black.", "Crabwire / muse: ", "muse / Own: Mine."]);

    let who = access::owner_session("session:test");
    memory::call(&app, &who, "memory_delete", json!({"scope": "general", "namespace": "facts", "key": "tea"}))
        .await
        .unwrap();
    assert!(run(&app, Service::Notion).await);
    assert_eq!(shown()[2], "General / Removed: Removed in Crabwire.");
    let status = status(&app, &who, Some(BASE)).unwrap();
    assert_eq!(status["services"][0]["notes"], 1);
    assert!(status["services"][0]["url"].as_str().unwrap().starts_with("https://www.notion.so/"));

    disconnect(&app, &who, Service::Notion).unwrap();
    assert!(claims::internal_secret(&app, &signin::secret_name(Service::Notion)).is_none());
    assert!(!run(&app, Service::Notion).await);
    assert!(state(&app, Service::Notion).last_error.is_none());
}

#[tokio::test]
async fn pages_thrown_away_come_back() {
    let app = App::for_tests(test_config(json!({})));
    let world = world(&app).await;
    write(&app, "general", "tea", "Tea", "Green.").await;
    connect(&app, Service::Notion, None).await.unwrap();
    // The page of the scope with all in it, then everything.
    for gone in [1..3, 0..5] {
        for thing in &mut world.lock().unwrap().things[gone] {
            thing.4 = true;
        }
        write(&app, "general", "tea", "Tea", &util::token(4)).await;
        write(&app, "general", &util::slugify(&util::token(4)), "New", "x").await;
        assert!(run(&app, Service::Notion).await);
        let shown = world.lock().unwrap().shown();
        assert!(shown.iter().any(|s| s.starts_with("General / Tea")), "{shown:?}");
        assert_eq!(shown.iter().filter(|s| s.starts_with(" / Crabwire")).count(), 1);
    }
}

#[tokio::test]
async fn one_refused_note_does_not_stop_the_others() {
    let app = App::for_tests(test_config(json!({})));
    let world = world(&app).await;
    connect(&app, Service::Notion, None).await.unwrap();
    world.lock().unwrap().dislikes = Some("odd".into());
    write(&app, "general", "a", "A", "odd").await;
    write(&app, "general", "b", "B", "fine").await;
    assert!(!run(&app, Service::Notion).await);
    assert!(world.lock().unwrap().shown().contains(&"General / B: fine".to_string()));
    let now = state(&app, Service::Notion);
    assert_eq!(now.last_error.as_deref(), Some("Notion refused 1 note: Invalid content"));
    assert!(now.next_retry_at.is_some());
    world.lock().unwrap().dislikes = None;
    assert!(run(&app, Service::Notion).await);
    assert!(state(&app, Service::Notion).last_error.is_none());
}

#[tokio::test]
async fn tokens_are_renewed_and_their_end_is_told() {
    let app = App::for_tests(test_config(json!({})));
    let world = world(&app).await;
    connect(&app, Service::Notion, None).await.unwrap();
    write(&app, "general", "a", "A", "one").await;
    // The service no longer takes the token, long before its time.
    let old = world.lock().unwrap().token;
    let name = signin::secret_name(Service::Notion);
    let kept = claims::internal_secret(&app, &name).unwrap().replace(&format!("\"t{old}\""), "\"stale\"");
    claims::store_secret(&app, &name, &kept).unwrap();
    assert!(run(&app, Service::Notion).await);
    assert_eq!(world.lock().unwrap().token, old + 1);

    let kept = claims::internal_secret(&app, &name).unwrap().replace(&format!("\"t{}\"", old + 1), "\"stale\"");
    claims::store_secret(&app, &name, &kept).unwrap();
    world.lock().unwrap().refresh_ends = true;
    write(&app, "general", "a", "A", "two").await;
    assert!(!run(&app, Service::Notion).await);
    let error = state(&app, Service::Notion).last_error.unwrap();
    assert_eq!(error, "Notion asks for a new sign-in. Connect it again.");
}

#[tokio::test]
async fn drive_gets_folders_files_and_the_archive() {
    let app = App::for_tests(test_config(json!({})));
    let world = world(&app).await;
    let who = access::owner_session("session:test");
    assert!(begin(&app, &who, Service::Drive, BASE, None).await.is_err(), "needs a client first");
    let wrong = Client { id: "id".into(), secret: Some("wrong".into()) };
    assert!(
        connect(&app, Service::Drive, Some(wrong)).await.unwrap_err().message.contains("does not know this client")
    );
    assert!(signin::drive_client(&app).is_none());

    write(&app, "general", "tea", "Tea/coffee", "Green.").await;
    connect(&app, Service::Drive, Some(google())).await.unwrap();
    let shown = || world.lock().unwrap().shown();
    let all = shown();
    assert_eq!(all[..2], [" / Crabwire: folder", "Crabwire / General: folder"]);
    assert!(all[2].starts_with("General / Tea coffee.md: ---\nid: ") && all[2].contains("Green."), "{all:?}");
    assert!(all[3].starts_with("Crabwire / crabwire-memory.zip: PK"));

    memory::call(&app, &who, "memory_delete", json!({"scope": "general", "namespace": "facts", "key": "tea"}))
        .await
        .unwrap();
    assert!(run(&app, Service::Drive).await);
    assert_eq!(shown().len(), 3);

    // The folder went into the bin at Google.
    world.lock().unwrap().things[0].4 = true;
    write(&app, "general", "b", "B", "x").await;
    assert!(run(&app, Service::Drive).await);
    assert_eq!(shown().iter().filter(|s| s.starts_with(" / Crabwire")).count(), 1);

    // A second sign-in needs no client.
    disconnect(&app, &who, Service::Drive).unwrap();
    connect(&app, Service::Drive, None).await.unwrap();
}

#[test]
fn only_the_owner_connects() {
    let app = App::for_tests(test_config(json!({})));
    let agent = Caller { owner: false, ..Caller::system("mcp") };
    assert!(status(&app, &agent, None).is_err());
    assert!(copy_now(&app, &agent, Service::Notion).is_err());
    assert!(disconnect(&app, &agent, Service::Notion).is_err());
}
