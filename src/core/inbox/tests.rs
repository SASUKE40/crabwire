use super::*;
use crate::{app::App, config::test_config};

fn app() -> SharedApp {
    App::for_tests(test_config(json!({})))
}
fn caller(agent: &str) -> Caller {
    Caller { agent: agent.into(), auth: AuthKind::Key, owner: false, ..Caller::system("mcp") }
}
fn put(app: &SharedApp, owner: &str, handle: &str, project: Option<&str>) -> i64 {
    if conversations::get(app, handle).unwrap().is_none() {
        let c = Conversation {
            handle: handle.into(),
            owner: owner.into(),
            destination: "mailbox".into(),
            ref_: Some("claude".into()),
            project: project.map(Into::into),
            status: "delivered".into(),
            from: json!({"kind": "agent", "agent": "claude"}),
            ..Default::default()
        };
        conversations::create(app, c).unwrap();
    }
    let body = json!({"subject": "s", "text": "hello", "trust": "owner", "from": {"agent": "claude"}});
    let item = NewItem {
        owner: owner.into(),
        handle: handle.into(),
        destination: "mailbox".into(),
        kind: "message".into(),
        project: project.map(Into::into),
        body: body.as_object().cloned().unwrap(),
    };
    push(app, item).unwrap()
}
async fn run(app: &SharedApp, who: &Caller, tool: &str, input: Value) -> Result<Value> {
    call(app, who, tool, input).await.map(|o| o.structured)
}
async fn cursors(app: &SharedApp, who: &Caller, input: Value) -> Vec<i64> {
    let out = run(app, who, "inbox", input).await.unwrap();
    out["items"].as_array().unwrap().iter().map(|i| i["cursor"].as_i64().unwrap()).collect()
}
fn digest(channel: &str, n: u64) -> NewItem {
    let body = json!({"block": "slack", "space": "acme", "channel": channel, "count": n, "trust": "external",
        "items": (0..n).collect::<Vec<_>>()});
    NewItem {
        owner: "codex".into(),
        destination: "slack".into(),
        kind: items::DIGEST.into(),
        body: body.as_object().cloned().unwrap(),
        ..Default::default()
    }
}

#[tokio::test]
async fn item_and_result_key_order() {
    let app = app();
    put(&app, "codex", "h_1", None);
    let out = run(&app, &caller("codex"), "inbox", json!({})).await.unwrap();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>().join(" ");
    assert_eq!(keys(&out), "items cursor open memory");
    assert_eq!(
        keys(&out["items"][0]),
        "cursor handle owner destination kind at subject text project trust from message_id"
    );
    assert_eq!(out["items"][0]["message_id"], "msg_1");
}

#[tokio::test]
async fn filtered_reads_lose_and_repeat_nothing() {
    let app = app();
    let who = caller("codex");
    let (a, b) = (put(&app, "codex", "h_a", None), put(&app, "codex", "h_b", None));
    assert_eq!(cursors(&app, &who, json!({"conversation": "h_b"})).await, [b]);
    let late = put(&app, "codex", "h_a", None);
    assert_eq!(cursors(&app, &who, json!({"conversation": "h_a"})).await, [a, late]);
    let c = put(&app, "codex", "h_b", None);
    assert_eq!(unread(&app, "codex").unwrap(), 1);
    assert_eq!(cursors(&app, &who, json!({})).await, [c]);
    assert!(cursors(&app, &who, json!({})).await.is_empty());
}

#[tokio::test]
async fn since_cursor_and_peek() {
    let app = app();
    let who = caller("codex");
    let (a, b) = (put(&app, "codex", "h_a", None), put(&app, "codex", "h_b", None));
    assert_eq!(cursors(&app, &who, json!({"peek": true})).await, [a, b]);
    assert_eq!(cursors(&app, &who, json!({"limit": 1})).await, [a]);
    assert_eq!(cursors(&app, &who, json!({})).await, [b]);
    assert_eq!(cursors(&app, &who, json!({"since_cursor": 0, "limit": 1})).await, [a], "old items return on request");
    assert!(cursors(&app, &who, json!({})).await.is_empty(), "but the position stays");
    let ack = run(&app, &who, "inbox_ack", json!({"cursor": 999})).await.unwrap();
    assert_eq!(ack, json!({"cursor": b}));
    assert_eq!(run(&app, &who, "inbox_ack", json!({"cursor": 1})).await.unwrap(), json!({"cursor": b}));
    assert!(run(&app, &who, "inbox_ack", json!({"cursor": 0})).await.is_err());
    let c = put(&app, "codex", "h_a", None);
    assert_eq!(cursors(&app, &who, json!({})).await, [c], "an ack past the end hides nothing new");
    let e = run(&app, &who, "inbox", json!({"limit": 51})).await.unwrap_err();
    assert_eq!(e.message, "Use a limit from 1 to 50.");
}

#[tokio::test]
async fn an_empty_filtered_read_reports_its_own_position() {
    let app = app();
    let who = caller("codex");
    put(&app, "codex", "h_a", None);
    let b = put(&app, "codex", "h_b", None);
    run(&app, &who, "inbox", json!({"conversation": "h_b"})).await.unwrap();
    let again = run(&app, &who, "inbox", json!({"handle": "h_b"})).await.unwrap();
    assert_eq!((again["items"].as_array().unwrap().len(), &again["cursor"]), (0, &json!(b)));
    let e = run(&app, &who, "inbox", json!({"handle": "h_b", "conversation": "h_a"})).await.unwrap_err();
    assert!(e.message.contains("differ"));
}

#[tokio::test]
async fn scopes_and_other_mailboxes() {
    let app = app();
    put(&app, "codex", "h_a", Some("atlas"));
    let general = put(&app, "codex", "h_b", None);
    put(&app, "grok", "h_c", None);
    let mut who = caller("codex");
    who.limits.scopes = Some(vec!["general".into()]);
    assert_eq!(cursors(&app, &who, json!({"peek": true})).await, [general]);
    assert_eq!(run(&app, &who, "inbox", json!({"project": "atlas"})).await.unwrap_err().status, 403);
    for hidden in ["h_a", "h_c", "h_missing"] {
        let e = run(&app, &who, "wait", json!({"conversation": hidden, "timeout_s": 0})).await.unwrap_err();
        assert_eq!(e.message, "Conversation not found.");
    }
    who.limits.scopes = Some(vec!["project:atlas".into()]);
    assert_eq!(cursors(&app, &who, json!({"project": "project:Atlas"})).await, [1]);
}

#[tokio::test]
async fn the_owner_reads_along_without_marking() {
    let app = app();
    let owner = Caller::system("console");
    let a = put(&app, "codex", "h_a", None);
    assert_eq!(cursors(&app, &owner, json!({"conversation": "h_a"})).await, [a]);
    assert!(cursors(&app, &owner, json!({"conversation": "h_a"})).await.is_empty());
    assert!(cursors(&app, &owner, json!({})).await.is_empty(), "messages of others are not in the owner's inbox");
    assert_eq!(cursors(&app, &caller("codex"), json!({})).await, [a]);
    let d = push(&app, digest("C1", 1)).unwrap();
    assert_eq!(cursors(&app, &owner, json!({})).await, [d], "their digests are");
}

#[tokio::test]
async fn wait_wakes_on_news_and_times_out() {
    let app = app();
    let waiting = |input: Value| {
        let app = app.clone();
        tokio::spawn(async move { run(&app, &caller("codex"), "wait", input).await.unwrap() })
    };
    let (one, two) = (waiting(json!({"timeout_s": 5})), waiting(json!({"timeout_s": 5})));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let a = put(&app, "codex", "h_a", None);
    let (one, two) = tokio::select! { x = one => (x.unwrap(), None), x = two => (x.unwrap(), Some(())) };
    let _ = two;
    assert_eq!((&one["timed_out"], &one["cursor"]), (&json!(false), &json!(a)));
    assert_eq!(unread(&app, "codex").unwrap(), 0);

    let out = run(&app, &caller("codex"), "wait", json!({"conversation": "h_a", "timeout_s": 0})).await.unwrap();
    let keys: Vec<_> = out.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["items", "cursor", "timed_out", "handle_status", "next", "memory"]);
    assert_eq!((&out["cursor"], &out["handle_status"]), (&json!(a), &json!("delivered")));
}

#[tokio::test]
async fn a_cancelled_conversation_ends_the_wait() {
    let app = app();
    put(&app, "codex", "h_a", None);
    let sender = caller("claude");
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move { wait_for(&app, &sender, Some("h_a"), 5.0).await.unwrap() })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    conversations::update(&app, "h_a", |c| c.status = CANCELLED.into()).unwrap();
    let out = waiting.await.unwrap();
    assert_eq!(out, json!({"items": [], "cursor": 0, "timed_out": false, "handle_status": "cancelled"}));
    let read = run(&app, &caller("codex"), "inbox", json!({"conversation": "h_a"})).await.unwrap();
    assert_eq!((read["items"].as_array().unwrap().len(), &read["handle_status"]), (0, &json!("cancelled")));
}

#[tokio::test]
async fn get_message_is_for_participants() {
    let app = app();
    let cursor = put(&app, "codex", "h_a", None);
    let id = format!("msg_{cursor}");
    for who in ["codex", "claude"] {
        let got = run(&app, &caller(who), "get_message", json!({"message_id": id})).await.unwrap();
        assert_eq!((&got["text"], &got["cursor"]), (&json!("hello"), &json!(cursor)));
        assert!(got["memory"].as_object().unwrap().contains_key("next"));
    }
    assert_eq!(unread(&app, "codex").unwrap(), 1);
    for (who, id) in
        [("grok", id.as_str()), ("codex", "msg_99"), ("codex", "msg_01"), ("codex", "msg_+1"), ("codex", "1")]
    {
        let e = run(&app, &caller(who), "get_message", json!({"message_id": id})).await.unwrap_err();
        assert_eq!(e.message, "message not found");
    }
}

#[test]
fn digests_of_a_channel_merge_until_read() {
    let app = app();
    let first = push(&app, digest("C1", 150)).unwrap();
    assert_eq!(push(&app, digest("C1", 100)).unwrap(), first);
    assert_ne!(push(&app, digest("C2", 1)).unwrap(), first);
    let merged = item(&app, first).unwrap().unwrap();
    assert_eq!((&merged["count"], merged["items"].as_array().unwrap().len()), (&json!(250), 200));
    let handle = merged["handle"].as_str().unwrap();
    assert!(!mark_read(&app, handle, None, Some(150)).unwrap(), "it grew since the reader looked");
    assert!(mark_read(&app, handle, None, Some(250)).unwrap());
    assert!(!is_unread(&app, handle).unwrap());
    assert!(push(&app, digest("C1", 1)).unwrap() > first);
}

#[test]
fn archived_conversations_disappear() {
    let app = app();
    put(&app, "codex", "h_a", None);
    conversations::set_archived(&app, "h_a", true).unwrap();
    assert!(after(&app, &caller("codex"), 0, 10).unwrap().is_empty());
    assert_eq!(unread(&app, "codex").unwrap(), 0);
}

#[test]
fn frames_name_the_first_requester() {
    let hop = |id: &str, trust: &str| json!({"id": id, "label": id, "origin": "mcp", "trust": trust});
    let from = |first: &str| {
        json!({"agent": "codex", "label": "Codex", "origin": "mcp", "requester": hop("Al", first),
            "chain": [hop("Al", first), hop("codex", "agent")]})
    };
    let text = frame_from(&from("external"), "agent", "[crabwire x");
    assert!(
        text.starts_with(
            "[crabwire from Codex (codex) in mcp, trust agent, triggered by Al (Al) in mcp, trust external]"
        )
    );
    assert!(text.contains("\n(crabwire x\n"));
    assert!(frame_from(&from("owner"), "agent", "x").contains(", requested by the owner]"));
    assert_eq!(frame_from(&from("owner"), "owner-agent", "[crabwire x"), "(crabwire x");
}

#[test]
fn wait_limits_by_agent() {
    let app = App::for_tests(test_config(json!({})));
    assert_eq!(wait_limits(&app, "codex"), (60.0, 200.0));
    assert_eq!(wait_limits(&app, "claude-code"), (45.0, 55.0));
}
