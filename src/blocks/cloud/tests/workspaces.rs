use super::*;
use crate::blocks::cloud::conductor::Conductor;

/// Path, status and body.
type Answer = (&'static str, u16, Value);

struct Fake {
    server: Server,
    /// Answers by path; others get the usual ones.
    own: Arc<Mutex<Vec<Answer>>>,
}

async fn fake() -> Fake {
    let own: Arc<Mutex<Vec<Answer>>> = Arc::default();
    let special = own.clone();
    let server = Server::start(move |s: &Seen| {
        let path = s.path.split('?').next().unwrap();
        if let Some((_, status, body)) = special.lock().unwrap().iter().find(|(p, ..)| *p == path) {
            return (*status, body.clone());
        }
        let row = |id: &str, name: &str| json!({"id": id, "name": name, "archivedAt": null});
        match (s.method.as_str(), path) {
            (_, "/projects") => match s.path.contains("offset=0") {
                true => (200, json!({"data": [row("p1", "Web App")], "hasMore": true})),
                false => (200, json!({"data": [row("p2", "Docs")], "hasMore": false})),
            },
            ("POST", "/workspaces") => {
                (201, json!({"workspaceId": "w9", "sessionId": "s9", "deepLink": "https://c/9"}))
            }
            (_, "/workspaces") => {
                let gone = json!({"id": "w2", "name": "old", "state": "archived"});
                (200, json!({"data": [row("w1", "berlin"), gone], "hasMore": false}))
            }
            (_, "/workspaces/w1/sessions") => {
                let gone = json!({"id": "s2", "name": "x", "archivedAt": "2026-01-01T00:00:00Z"});
                (200, json!({"data": [row("s1", "Fix"), gone], "hasMore": false}))
            }
            (_, "/sessions/s2") => (200, json!({"id": "s2", "archivedAt": "2026-01-01T00:00:00Z"})),
            (_, "/sessions/s9/status") => (200, json!({"status": "idle"})),
            ("GET", "/sessions/s9/messages") => (200, json!({"data": [], "hasMore": false})),
            ("POST", _) => (200, json!({"messageId": s.json()["messageId"], "state": "queued"})),
            _ => (200, json!({"id": "s1", "archivedAt": null})),
        }
    })
    .await;
    Fake { server, own }
}

impl Fake {
    fn app(&self) -> (SharedApp, Arc<Conductor>) {
        let settings = json!({"api_url": self.server.url, "agent": "claude"});
        let app = app_with(json!({"conductor": settings}), &[("CONDUCTOR_API_KEY", "s3cret")]);
        let block = conductor::make(app.block("conductor").unwrap().cfg().clone()).unwrap();
        (app, Arc::new(block))
    }
    fn says(&self, path: &'static str, status: u16, body: Value) {
        self.own.lock().unwrap().insert(0, (path, status, body));
    }
}

async fn follow(app: &SharedApp, block: &Conductor) {
    app.store.with(|c| Ok(c.execute("UPDATE conductor_runs SET next_at=0", [])?)).unwrap();
    block.follow(app).await.unwrap();
}
fn said(role: &str, text: &str) -> Value {
    json!({"id": format!("m-{text}"), "type": role, "content": text})
}

#[tokio::test]
async fn projects_and_sessions_are_targets() {
    let fake = fake().await;
    let (_app, block) = fake.app();
    let rows = block.targets(&_app).await.unwrap();
    let shown: Vec<_> = rows.iter().map(|t| (t.kind.as_str(), t.id.as_str(), t.slugs[0].as_str())).collect();
    assert_eq!(shown[..2], [("project", "web-app", "conductor-web-app"), ("project", "docs", "conductor-docs")]);
    assert_eq!((shown.len(), shown[2].0, shown[2].1), (3, "session", "s1"));
    assert_eq!(fake.server.seen()[0].header("user-agent"), "crabwire Conductor Cloud");
    assert_eq!(fake.server.to("GET /projects?")[1].path, "/projects?limit=100&offset=1");
}

#[tokio::test]
async fn work_in_a_project_is_followed_to_its_answer() {
    let fake = fake().await;
    let (app, block) = fake.app();
    let sent = send(&app, &claude(), "conductor-web-app", "Fix the menu").await;
    let handle = handle_of(&sent);
    assert_eq!(
        (&sent["agent"], &sent["session_id"], &sent["status"]),
        (&json!("conductor"), &json!("s9"), &json!("queued"))
    );
    assert_eq!((&sent["to"], &sent["url"]), (&json!("conductor:session:s9"), &json!("https://c/9")));
    let made = fake.server.to("POST /workspaces")[0].json();
    assert_eq!(
        (&made["projectId"], &made["agent"], &made["model"]),
        (&json!("p1"), &json!("claude"), &json!("opus-5-5-1m"))
    );
    assert!(made["name"].as_str().unwrap().contains("Fix the menu"));
    let posted = fake.server.to("POST /sessions/s9/messages")[0].json();
    assert!(posted["message"].as_str().unwrap().contains(&format!("reply(conversation=\"{handle}\"")));

    follow(&app, &block).await;
    assert_eq!(status(&app, &handle), "delivered", "idle without a text is not the end");
    let looked = fake.server.to("GET /sessions/s9/messages").pop().unwrap();
    assert!(looked.path.ends_with(&format!("after={}", posted["messageId"].as_str().unwrap())));

    let transcript = json!([
        said("assistant", "Looking"),
        said("assistant", "Fixed s3cret"),
        said("user", "Next"),
        said("assistant", "No")
    ]);
    fake.says("/sessions/s9/messages", 200, json!({"data": transcript, "hasMore": false}));
    follow(&app, &block).await;
    let all = answers(&app, &handle);
    assert!(all.len() == 1 && all[0].1.contains("Fixed [credential]"), "{all:?}");
    assert_eq!(status(&app, &handle), "answered");
    let looks = fake.server.seen().len();
    follow(&app, &block).await;
    assert_eq!(fake.server.seen().len(), looks, "nothing left to follow");
}

#[tokio::test]
async fn an_answer_with_the_tools_wins() {
    let fake = fake().await;
    let (app, block) = fake.app();
    let handle = handle_of(&send(&app, &claude(), "conductor-docs", "Write").await);
    let conductor = agent("conductor", Trust::OwnerAgent);
    messaging::reply(&app, &conductor, json!({"conversation": handle, "text": "Mine"})).await.unwrap();
    fake.says("/sessions/s9/messages", 200, json!({"data": [said("assistant", "Theirs")], "hasMore": false}));
    follow(&app, &block).await;
    let all = answers(&app, &handle);
    assert!(all.len() == 1 && all[0].1.contains("Mine"), "{all:?}");
}

#[tokio::test]
async fn sessions_of_people_are_not_read() {
    let fake = fake().await;
    let (app, block) = fake.app();
    send(&app, &claude(), "conductor:session:s1", "Hello").await;
    follow(&app, &block).await;
    assert!(fake.server.to("GET /sessions/s1/status").is_empty());
    let e = messaging::send(&app, &claude(), json!({"to": "conductor:session:s2", "task": "x"})).await.unwrap_err();
    assert!(e.message.contains("archived"), "{e}");
}

#[tokio::test]
async fn an_unconfirmed_message_is_pending_and_followed() {
    let fake = fake().await;
    let (app, block) = fake.app();
    fake.says("/sessions/s9/messages", CUT, Value::Null);
    let sent = send(&app, &claude(), "conductor-docs", "Write").await;
    assert_eq!(sent["status"], "pending");
    let ids: Vec<Value> =
        fake.server.to("POST /sessions/s9/messages").iter().map(|s| s.json()["messageId"].clone()).collect();
    assert!(ids.len() == 2 && ids[0] == ids[1]);
    fake.says("/sessions/s9/messages", 200, json!({"data": [said("assistant", "There")], "hasMore": false}));
    follow(&app, &block).await;
    assert_eq!(status(&app, &handle_of(&sent)), "answered");
}

#[tokio::test]
async fn failures_and_the_deadline() {
    let fake = fake().await;
    let (app, block) = fake.app();
    let gone = handle_of(&send(&app, &claude(), "conductor-docs", "One").await);
    let late = handle_of(&send(&app, &claude(), "conductor-docs", "Two").await);
    app.store.with(|c| Ok(c.execute("UPDATE conductor_runs SET deadline=1 WHERE handle=?1", [&late])?)).unwrap();
    app.store.with(|c| Ok(c.execute("UPDATE conductor_runs SET session='lost' WHERE handle=?1", [&gone])?)).unwrap();
    fake.says("/sessions/lost/status", 404, json!({"userMessage": "No such session", "retryable": false}));
    follow(&app, &block).await;
    assert_eq!((status(&app, &gone).as_str(), status(&app, &late).as_str()), ("failed", "expired"));
    assert!(answers(&app, &gone)[0].1.contains("No such session"));
}

#[tokio::test]
async fn a_session_that_stopped_is_reported_with_its_reason() {
    for (state, reason) in [
        (json!({"status": "error", "errorMessage": "No credit s3cret", "lastError": "E_CREDIT"}), Some("No credit")),
        (json!({"status": "error", "lastError": "Model is gone", "lastErrorAt": "2026-01-01"}), Some("Model is gone")),
        (json!({"status": "error", "lastError": {"message": "Bad key", "retryable": false}}), Some("Bad key")),
        (json!({"status": "error"}), Some("no reason given")),
        (json!({"status": "error", "lastError": {"message": "Overloaded", "retryable": true}}), None),
        (json!({"status": "working", "lastError": "An older one"}), None),
    ] {
        let fake = fake().await;
        let (app, block) = fake.app();
        let handle = handle_of(&send(&app, &claude(), "conductor-docs", "Write").await);
        fake.says("/sessions/s9/status", 200, state.clone());
        follow(&app, &block).await;
        let all = answers(&app, &handle);
        match reason {
            Some(reason) => {
                assert_eq!(status(&app, &handle), "failed", "{state}");
                assert!(all.len() == 1 && all[0].1.contains(reason) && !all[0].1.contains("s3cret"), "{all:?}");
            }
            None => assert_eq!((status(&app, &handle).as_str(), all.len()), ("delivered", 0), "{state}"),
        }
    }
}

#[tokio::test]
async fn a_rate_limit_stops_every_call() {
    let fake = fake().await;
    let (app, block) = fake.app();
    fake.says("/projects", 429, json!({"userMessage": "Slow down"}));
    let e = block.targets(&app).await.unwrap_err();
    assert!(e.message.contains("Slow down"), "{e}");
    let seen = fake.server.seen().len();
    let e = block.targets(&app).await.unwrap_err();
    assert_eq!((e.status, fake.server.seen().len()), (429, seen));
    assert!(e.message.contains("40 seconds") || e.message.contains("39 seconds"), "{e}");
}
