use super::*;
use std::time::Duration;

/// Waits for a background turn to end.
async fn ended(app: &SharedApp, handle: &str) -> String {
    for _ in 0..200 {
        let now = status(app, handle);
        if now != "working" {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the turn did not end");
}

fn amp_app(url: &str) -> SharedApp {
    app_with(json!({"amp-cloud": {"api_url": url, "project": "web"}}), &[("AMP_API_KEY", "s3cret")])
}
fn message(id: &str, role: &str, text: &str, at: f64) -> Value {
    json!({
        "messageID": id, "role": role, "content": [{"type": "text", "text": text}], "createdAt": util::iso(at),
        "stopReason": "end_turn",
    })
}

#[tokio::test]
async fn amp_answers_and_continues() {
    let asked = Arc::new(Mutex::new(0));
    let count = asked.clone();
    let server = Server::start(move |s: &Seen| {
        let path = s.path.split('?').next().unwrap();
        let mut n = count.lock().unwrap();
        match (s.method.as_str(), path) {
            ("POST", _) => {
                *n += 1;
                (200, json!({"thread": {"id": "T-1"}, "messageID": format!("q{n}")}))
            }
            (_, "/threads/T-1/metadata") => {
                (200, json!({"agentState": {"state": "idle", "updatedAt": util::iso(util::now() + 5.0)}}))
            }
            _ if s.path.contains("cursor=p2") => {
                (200, json!({"messages": [message(&format!("a{n}"), "assistant", &format!("Answer {n} s3cret"), util::now())]}))
            }
            _ => {
                let all: Vec<Value> = (1..=*n).map(|i| message(&format!("q{i}"), "user", "?", util::now())).collect();
                (200, json!({"messages": all, "nextCursor": "p2"}))
            }
        }
    })
    .await;
    let app = amp_app(&server.url);
    let sent = send(&app, &claude(), "amp-cloud", "Look").await;
    let handle = handle_of(&sent);
    assert_eq!((&sent["status"], &sent["to"]), (&json!("working"), &json!("amp-cloud:session:cloud")));
    assert_eq!(sent["conversation"], json!(handle));
    assert_eq!(ended(&app, &handle).await, "answered");
    let first = server.to("POST /threads")[0].json();
    assert_eq!(first["project"], "web");
    assert!(first["message"].as_str().unwrap().ends_with(" that message only."));
    let block = app.block("amp-cloud").unwrap();
    let result = block.result(&app, &claude(), &handle, 0).await.unwrap();
    assert!(result["final"].as_str().unwrap().contains("Answer 1 [credential]"), "{result}");
    assert_eq!(result["error"], Value::Null);

    messaging::reply(&app, &claude(), json!({"conversation": handle, "text": "More"})).await.unwrap();
    assert_eq!(ended(&app, &handle).await, "answered");
    assert!(server.to("POST /threads/T-1/messages")[0].json()["message"].as_str().unwrap().contains("More"));
    let result = block.result(&app, &claude(), &handle, 0).await.unwrap();
    assert!(result["final"].as_str().unwrap().contains("Answer 2"));
}

#[tokio::test]
async fn amp_keeps_the_thread_when_time_runs_out() {
    let server = Server::start(|s: &Seen| match s.method.as_str() {
        "POST" => (200, json!({"thread": {"id": "T-1"}, "messageID": "q1"})),
        _ => (200, json!({"agentState": {"state": "running"}})),
    })
    .await;
    let app = amp_app(&server.url);
    let handle = handle_of(&send(&app, &claude(), "amp-cloud", "Look").await);
    let busy = messaging::reply(&app, &claude(), json!({"conversation": handle, "text": "Hm"})).await;
    assert_eq!(busy.unwrap_err().status, 409);
    assert_eq!(ended(&app, &handle).await, "failed");
    let result = app.block("amp-cloud").unwrap().result(&app, &claude(), &handle, 0).await.unwrap();
    assert!(result["error"].as_str().unwrap().contains("in time") && result["final"].is_null());
    messaging::reply(&app, &claude(), json!({"conversation": handle, "text": "Go on"})).await.unwrap();
    ended(&app, &handle).await;
    assert_eq!(server.to("POST /threads/T-1/messages").len(), 1);
}

#[tokio::test]
async fn amp_refuses_a_repeated_page() {
    let server = Server::start(|s: &Seen| match s.path.as_str() {
        "/threads" => (200, json!({"thread": {"id": "T-1"}})),
        "/threads/T-1/metadata" => (200, json!({"agentState": {"state": "idle"}})),
        _ => (200, json!({"messages": [], "nextCursor": "same"})),
    })
    .await;
    let app = amp_app(&server.url);
    let handle = handle_of(&send(&app, &claude(), "amp-cloud", "Look").await);
    assert_eq!(ended(&app, &handle).await, "failed");
    assert_eq!(server.to("GET /threads/T-1/messages").len(), 2);
}

#[tokio::test]
async fn what_managed_agents_refuse() {
    let app = amp_app("http://127.0.0.1:9");
    for task in [json!({"task": "the key is s3cret"}), json!({"task": "x", "repos": ["a/b"]})] {
        let mut args = json!({"to": "amp-cloud"});
        args.as_object_mut().unwrap().extend(task.as_object().unwrap().clone());
        let e = messaging::send(&app, &claude(), args).await.unwrap_err();
        assert!(e.status == 400 && !e.message.contains("s3cret"), "{e}");
    }
    let app = app_with(json!({"amp-cloud": {}}), &[]);
    let e = messaging::send(&app, &claude(), json!({"to": "amp-cloud", "task": "x"})).await.unwrap_err();
    assert!(e.message.contains("connect"), "{e}");
    assert_eq!(app.block("amp-cloud").unwrap().health(&app, true)["configured"], false);
}

#[tokio::test]
async fn a_restart_ends_turns() {
    let server = Server::start(|_| (200, json!({"thread": {"id": "T-1"}, "agentState": {"state": "running"}}))).await;
    let app = amp_app(&server.url);
    let handle = handle_of(&send(&app, &claude(), "amp-cloud", "Look").await);
    app.block("amp-cloud").unwrap().clone().start(app.clone()).await.unwrap();
    assert_eq!(status(&app, &handle), "failed");
    assert!(answers(&app, &handle)[0].1.contains("restarted"));
}

#[tokio::test]
async fn antigravity_continues_from_the_last_good_turn() {
    let turn = Arc::new(Mutex::new(0));
    let count = turn.clone();
    let server = Server::start(move |s: &Seen| {
        let mut n = count.lock().unwrap();
        if s.method == "POST" {
            *n += 1;
            return (200, json!({"id": format!("i{n}"), "status": "queued"}));
        }
        let steps = json!([
            {"type": "user_input", "content": [{"type": "text", "text": "?"}]},
            {"type": "thought"}, {"type": "model_output", "content": [{"type": "text", "text": "Fine"}]},
        ]);
        match *n {
            2 => (200, json!({"id": "i2", "status": "failed", "environment_id": "env2"})),
            _ => (200, json!({"id": "i1", "status": "completed", "environment_id": "env1", "steps": steps})),
        }
    })
    .await;
    let blocks = json!({"antigravity-cloud": {"api_url": server.url}});
    let app = app_with(blocks, &[("GEMINI_API_KEY", "s3cret")]);
    let handle = handle_of(&send(&app, &claude(), "antigravity-cloud:session:cloud", "Look").await);
    assert_eq!(ended(&app, &handle).await, "answered");
    for want in ["failed", "answered"] {
        messaging::reply(&app, &claude(), json!({"conversation": handle, "text": "More"})).await.unwrap();
        assert_eq!(ended(&app, &handle).await, want);
    }
    let posts = server.to("POST /interactions");
    let from = |n: usize| (posts[n].json()["environment"].clone(), posts[n].json()["previous_interaction_id"].clone());
    assert_eq!(from(0), (json!("remote"), Value::Null));
    assert_eq!(from(1), (json!("env1"), json!("i1")));
    assert_eq!(from(2), (json!("env1"), json!("i1")), "the failed turn left nothing");
    assert_eq!((posts[0].header("x-goog-api-key"), posts[0].header("api-revision")), ("s3cret", "2026-05-20"));
    assert_eq!((&posts[0].json()["background"], posts[0].header("authorization")), (&json!(true), ""));
}
