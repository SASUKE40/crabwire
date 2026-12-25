use super::*;
use axum::{body::Body, http::Request};
use tower::ServiceExt;

const PROJECT: &str = "bc-0f3a9c1b-e27d-4456-8a1b-0123456789ab";

/// Cursor with the state it reports for every run.
struct Fake {
    server: Server,
    run: Arc<Mutex<Value>>,
}

async fn fake() -> Fake {
    let run = Arc::new(Mutex::new(json!({"status": "RUNNING"})));
    let (state, count) = (run.clone(), Mutex::new(0));
    let server = Server::start(move |s: &Seen| {
        if s.method == "GET" {
            return (200, state.lock().unwrap().clone());
        }
        let mut n = count.lock().unwrap();
        *n += 1;
        let made = json!({"id": format!("run{n}"), "agentId": "bc1"});
        let refused = state.lock().unwrap()["post"].as_u64();
        match refused {
            Some(status) if state.lock().unwrap()["only"].as_str().is_none_or(|p| p == s.path) => {
                (status as u16, json!({"error": {"code": state.lock().unwrap()["code"], "message": "s3cret words"}}))
            }
            _ => (200, json!({"run": made, "agent": {"id": "bc1"}})),
        }
    })
    .await;
    Fake { server, run }
}

impl Fake {
    fn says(&self, run: Value) {
        *self.run.lock().unwrap() = run;
    }
    fn app(&self, account: Option<&str>) -> (SharedApp, Arc<Cloud>) {
        let settings = json!({"cursor": {"cursor": {"account": account}}, "api_url": {"cursor": self.server.url}});
        let env = cursor::env(account);
        let app = app_with(json!({"cloud-session": settings}), &[(&env, "s3cret")]);
        let block = sessions::build(&app, cloud(&app).cfg().clone()).unwrap();
        (app, block)
    }
    /// Runs asked for so far.
    fn posts(&self) -> Vec<Seen> {
        self.server.to("POST /")
    }
}

/// Lets the time until the next look pass, then looks.
async fn poll(app: &SharedApp, block: &Arc<Cloud>) {
    app.store.with(|c| Ok(c.execute("UPDATE cursor_runs SET next_at=1 WHERE next_at>0", [])?)).unwrap();
    block.poll(app).await.unwrap();
}
async fn wake_cursor(app: &SharedApp, who: &Caller, task: &str) -> Value {
    send(app, who, "agent:cursor", task).await
}

#[tokio::test]
async fn messages_of_a_lane_run_one_after_the_other() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    let first = wake_cursor(&app, &claude(), "One").await;
    assert_eq!((&first["fired"], fake.posts()[0].path.as_str()), (&json!(true), "/agents"), "{first}");
    assert_eq!(fake.posts()[0].json().get("mode"), None);
    let second = wake_cursor(&app, &claude(), "Two").await;
    assert!(second["note"].as_str().unwrap().contains("earlier"), "{second}");
    assert_eq!(fake.posts().len(), 1);
    poll(&app, &block).await;
    assert_eq!(fake.posts().len(), 1, "still running");

    fake.says(json!({"status": "FINISHED", "result": "Done s3cret".repeat(2000)}));
    poll(&app, &block).await;
    let (kind, text) = answers(&app, &handle_of(&first)).remove(0);
    assert!(text.contains("Done [credential]") && text.len() < 21_000, "{kind}");
    assert_eq!(status(&app, &handle_of(&first)), "answered");
    assert_eq!(fake.posts()[1].path, "/agents/bc1/runs");
    assert!(fake.posts()[1].json()["prompt"]["text"].as_str().unwrap().contains("Two"));

    fake.says(json!({"status": "ERROR"}));
    poll(&app, &block).await;
    assert!(answers(&app, &handle_of(&second))[0].1.contains("ERROR"));
}

#[tokio::test]
async fn others_can_only_ask_for_a_plan() {
    let fake = fake().await;
    let (app, _) = fake.app(Some(PROJECT));
    wake_cursor(&app, &agent("bob", Trust::Agent), "Delete it").await;
    let post = &fake.posts()[0];
    assert_eq!((post.path.as_str(), &post.json()["mode"]), ("/agents", &json!("plan")));
    wake_cursor(&app, &claude(), "Build it").await;
    let post = &fake.posts()[1];
    assert_eq!(post.path, format!("/projects/{PROJECT}/chats"), "another sender, another lane");
}

#[tokio::test]
async fn an_agent_that_is_busy_or_gone() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    fake.says(json!({"post": 409}));
    let sent = wake_cursor(&app, &claude(), "One").await;
    assert_eq!(sent["fired"], true);
    fake.says(json!({"status": "RUNNING"}));
    poll(&app, &block).await;
    assert_eq!(fake.posts().len(), 2);

    // Refused outright: nothing waits, and the core says why.
    let app = fake.app(None).0;
    fake.says(json!({"post": 400}));
    let sent = wake_cursor(&app, &claude(), "One").await;
    assert_eq!((&sent["fired"], &sent["reason"]), (&json!(false), &json!("http_refused")));
}

#[tokio::test]
async fn an_archived_agent_is_replaced() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    wake_cursor(&app, &claude(), "One").await;
    fake.says(json!({"status": "FINISHED", "result": "Done"}));
    poll(&app, &block).await;
    fake.says(json!({"status": "RUNNING", "post": 409, "code": "agent_archived", "only": "/agents/bc1/runs"}));
    let sent = wake_cursor(&app, &claude(), "Two").await;
    assert!(sent["fired"] == true && !sent["note"].as_str().unwrap().contains("earlier"), "{sent}");
    let paths: Vec<String> = fake.posts().into_iter().map(|s| s.path).collect();
    assert_eq!(paths, ["/agents", "/agents/bc1/runs", "/agents"]);
}

#[tokio::test]
async fn a_lasting_conflict_is_no_reason_to_wait() {
    for (code, why) in [
        ("project_archived", "project is archived"),
        ("agent_archived", "chat is archived"),
        ("chat_limit_reached", "open chats"),
    ] {
        let fake = fake().await;
        let (app, block) = fake.app(Some(PROJECT));
        wake_cursor(&app, &claude(), "One").await;
        let second = handle_of(&wake_cursor(&app, &claude(), "Two").await);
        fake.says(json!({"status": "FINISHED", "result": "Done", "post": 409, "code": code}));
        poll(&app, &block).await;
        let all = answers(&app, &second);
        assert!(all.len() == 1 && all[0].1.contains(why) && !all[0].1.contains("words"), "{code}: {all:?}");
        let third = wake_cursor(&app, &claude(), "Three").await;
        assert_eq!((&third["fired"], &third["reason"]), (&json!(false), &json!("http_refused")), "{code}");
        let posts = fake.posts().len();
        poll(&app, &block).await;
        assert_eq!(fake.posts().len(), posts, "{code}");
    }
}

#[tokio::test]
async fn waiting_for_a_busy_agent_ends() {
    for (status, code) in [(409, "agent_busy"), (409, "something_new"), (429, "rate_limit_exceeded")] {
        let fake = fake().await;
        let (app, block) = fake.app(None);
        wake_cursor(&app, &claude(), "One").await;
        let handle = handle_of(&wake_cursor(&app, &claude(), "Two").await);
        fake.says(json!({"status": "FINISHED", "result": "Done", "post": status, "code": code}));
        for _ in 0..3 {
            poll(&app, &block).await;
        }
        assert_eq!((fake.posts().len(), answers(&app, &handle).len()), (4, 0), "{code}");
        app.store.with(|c| Ok(c.execute("UPDATE cursor_runs SET deadline=1 WHERE state='queued'", [])?)).unwrap();
        poll(&app, &block).await;
        let all = answers(&app, &handle);
        assert!(all.len() == 1 && all[0].1.contains("nothing was started"), "{code}: {all:?}");
        poll(&app, &block).await;
        assert_eq!(fake.posts().len(), 5, "{code}");
    }
}

#[tokio::test]
async fn a_restart_sends_nothing_twice() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    let first = wake_cursor(&app, &claude(), "One").await;
    app.store.with(|c| Ok(c.execute("UPDATE cursor_runs SET state='posting'", [])?)).unwrap();
    let second = wake_cursor(&app, &claude(), "Two").await;
    cursor::report_lost(&block, &app).await.unwrap();
    assert!(answers(&app, &handle_of(&first))[0].1.contains("not sent again"));
    poll(&app, &block).await;
    assert_eq!(fake.posts().len(), 2, "only the message that waited");
    assert!(fake.posts()[1].json()["prompt"]["text"].as_str().unwrap().contains("Two"));
    assert!(answers(&app, &handle_of(&second)).is_empty());
}

#[tokio::test]
async fn a_message_that_waited_in_vain_is_answered() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    wake_cursor(&app, &claude(), "One").await;
    let second = wake_cursor(&app, &claude(), "Two").await;
    fake.says(json!({"status": "CANCELLED", "post": 422}));
    poll(&app, &block).await;
    let all = answers(&app, &handle_of(&second));
    assert!(all.len() == 1 && all[0].1.contains("did not take"), "{all:?}");
    assert_eq!(status(&app, &handle_of(&second)), "answered");
}

#[tokio::test]
async fn an_answer_of_its_own_wins() {
    let fake = fake().await;
    let (app, block) = fake.app(None);
    let sent = wake_cursor(&app, &claude(), "One").await;
    let handle = handle_of(&sent);
    let cursor = agent("cursor", Trust::OwnerAgent);
    messaging::reply(&app, &cursor, json!({"conversation": handle, "text": "Mine"})).await.unwrap();
    fake.says(json!({"status": "FINISHED", "result": "Theirs"}));
    poll(&app, &block).await;
    let all = answers(&app, &handle);
    assert!(all.len() == 1 && all[0].1.contains("Mine"), "{all:?}");
}

async fn hook(app: &SharedApp, path: &str, secret: &str, body: &str) -> u16 {
    let sign = format!("sha256={}", hex::encode(util::hmac_sha256(secret.as_bytes(), body.as_bytes())));
    let request = Request::post(path).header("X-Webhook-Signature", sign).body(Body::from(body.to_string())).unwrap();
    let router = cloud(app).routes().unwrap().with_state(app.clone());
    router.oneshot(request).await.unwrap().status().as_u16()
}

#[tokio::test]
async fn a_webhook_only_brings_the_poll_forward() {
    let fake = fake().await;
    let (app, block) = fake.app(Some(PROJECT));
    let sent = wake_cursor(&app, &claude(), "One").await;
    let post = fake.posts()[0].json();
    let lane = post["conversationKey"].as_str().unwrap().to_string();
    let (url, secret) = (post["webhook"]["url"].as_str().unwrap(), post["webhook"]["secret"].as_str().unwrap());
    let path = url.strip_prefix("https://crabwire.example.com").unwrap();
    assert_eq!(path, format!("/hooks/cursor/cloud-session/{lane}"));

    let chat = json!({"id": "c1", "projectId": PROJECT, "conversationKey": lane});
    let event = json!({
        "event": "statusChange", "status": "FINISHED", "id": "bc1", "runId": "run1", "chat": chat, "result": "Forged",
    });
    let body = event.to_string();
    assert_eq!(hook(&app, path, "wrong", &body).await, 401);
    assert_eq!(hook(&app, &path.replace(&lane, &"0".repeat(64)), secret, &body).await, 401);
    assert_eq!(hook(&app, &path.replace(&lane, "abc"), secret, &body).await, 404);
    assert_eq!(hook(&app, &path.replace("cloud-session", "other"), secret, &body).await, 404);
    assert_eq!(hook(&app, path, "wrong", &" ".repeat(64 * 1024 + 1)).await, 413);
    assert_eq!(hook(&app, path, secret, "{}").await, 400);
    let mut foreign = event.clone();
    foreign["chat"]["conversationKey"] = "x".into();
    assert_eq!(hook(&app, path, secret, &foreign.to_string()).await, 400);
    block.poll(&app).await.unwrap();
    assert!(fake.server.to("GET /").is_empty(), "nothing is due yet");

    assert_eq!(hook(&app, path, secret, &body).await, 204);
    fake.says(json!({"status": "FINISHED", "result": "Real"}));
    block.poll(&app).await.unwrap();
    assert_eq!(fake.server.to("GET /agents/bc1/runs/run1").len(), 1);
    let all = answers(&app, &handle_of(&sent));
    assert!(all.len() == 1 && all[0].1.contains("Real") && !all[0].1.contains("Forged"), "{all:?}");
}
