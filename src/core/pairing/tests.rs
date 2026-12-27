use super::*;
use crate::core::visibility;
use crate::http::login::tests::{Answer, BASE, app, call, sign_in};

const OWNER_KEY: &str = "owner-key-0123456789-0123456789";

fn owner() -> Caller {
    Caller::system("mcp")
}

async fn tool(app: &SharedApp, name: &str, args: Value) -> Result<Value> {
    Ok(super::call(app, &owner(), name, args).await?.structured)
}

async fn code(app: &SharedApp, agent: &str) -> String {
    tool(app, "connect_code", json!({"agent": agent})).await.unwrap()["code"].as_str().unwrap().to_string()
}

async fn redeem_code(app: &SharedApp, code: &str) -> Answer {
    call(app, "POST", "/connect", &[], &json!({"code": code}).to_string()).await
}

#[tokio::test]
async fn a_code_becomes_one_key() {
    let app = app(json!({}));
    let made = tool(&app, "connect_code", json!({"agent": " Helper ", "client": "cli"})).await.unwrap();
    let code = made["code"].as_str().unwrap();
    assert!(code.len() == 11 && &code[5..6] == "-");
    assert_eq!(made["redeem"], format!("POST {BASE}/connect with {{\"code\": \"{code}\"}}"));
    assert_eq!((&made["agent"], &made["expires_in_s"]), (&json!("helper"), &json!(600)));

    let typed = format!(" {} ", code.to_lowercase().replace('-', " "));
    let res = redeem_code(&app, &typed).await;
    assert_eq!((res.status, res.header("cache-control")), (200, "no-store"));
    let got = res.json();
    let members: Vec<&String> = got.as_object().unwrap().keys().collect();
    let want = ["agent", "project", "client", "key_id", "key", "mcp_url", "inbox_events_url", "header", "note"];
    assert_eq!(members, want);
    assert_eq!(got["header"], "Authorization: Bearer <key>");
    assert_eq!(got["mcp_url"], "https://crabwire.example.com/mcp");

    let key = lookup(&app, got["key"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!((key.agent.as_str(), key.client.as_deref()), ("helper", Some("cli")));
    assert_eq!(key.id, got["key_id"].as_str().unwrap());
    assert_eq!(key.grants, ["agent:helper", "*"]);
    assert_eq!(agents(&app).unwrap(), ["helper"]);
    assert!(lookup(&app, "crabwire_other").unwrap().is_none());

    let again = redeem_code(&app, code).await;
    assert_eq!((again.status, &again.json()["error"]), (400, &json!("invalid_grant")));
    for body in ["", "{}", "{\"code\":7}", "[]"] {
        assert_eq!(call(&app, "POST", "/connect", &[], body).await.status, 400);
    }
}

#[tokio::test]
async fn concurrent_and_late_redemption() {
    let app = app(json!({}));
    let one = code(&app, "helper").await;
    let (a, b) = tokio::join!(redeem_code(&app, &one), redeem_code(&app, &one));
    assert_eq!(a.status + b.status, 600);
    let late = code(&app, "helper").await;
    app.store.with(|c| Ok(c.execute("UPDATE pair_codes SET expires_at=?1", [util::now() - 1.0])?)).unwrap();
    assert_eq!(redeem_code(&app, &late).await.status, 400);
}

#[tokio::test]
async fn names_and_clients_are_checked() {
    let app = app(json!({}));
    for agent in ["", "-a", "a_b", "slack", "Memory", &"a".repeat(41)] {
        assert!(tool(&app, "connect_code", json!({"agent": agent})).await.is_err(), "{agent}");
    }
    let long = "x".repeat(121);
    assert!(tool(&app, "connect_code", json!({"agent": "a", "client": long})).await.is_err());
}

#[test]
fn configured_scopes_become_grants() {
    let app = app(json!({"auth": {"key_scopes": {"helper": ["general", "agent:helper"], "one": "general"}}}));
    let to = |agent: &str, project: Option<&str>| Grantee {
        agent: agent.into(),
        project: project.map(str::to_string),
        client: None,
    };
    assert_eq!(grants(&app, &to("helper", Some("x"))).unwrap(), ["agent:helper", "general", "project:x"]);
    assert_eq!(grants(&app, &to("one", None)).unwrap(), ["agent:one", "general"]);
}

#[tokio::test]
async fn keys_are_listed_and_revoked() {
    let app = app(json!({}));
    let (first, token) = issue(&app, "helper", None, None, "claude").unwrap();
    let (second, _) = issue(&app, "helper", None, Some("cli"), "owner").unwrap();
    lookup(&app, &token).unwrap().unwrap();
    let keys = tool(&app, "connect_list", json!({})).await.unwrap()["keys"].clone();
    assert_eq!((&keys[0]["id"], &keys[1]["id"]), (&json!(second), &json!(first)));
    assert_eq!((&keys[1]["created_by"], &keys[1]["revoked_at"]), (&json!("claude"), &Value::Null));
    assert!(keys[1]["last_used_at"].is_string() && keys[0]["last_used_at"].is_null());

    assert!(tool(&app, "connect_revoke", json!({})).await.is_err());
    assert_eq!(tool(&app, "connect_revoke", json!({"key_id": "ak_no"})).await.unwrap_err().status, 404);
    assert_eq!(tool(&app, "connect_revoke", json!({"key_id": first})).await.unwrap(), json!({"revoked": 1}));
    assert!(lookup(&app, &token).unwrap().is_none());
    assert_eq!(tool(&app, "connect_revoke", json!({"key_id": first})).await.unwrap(), json!({"revoked": 0}));
    assert_eq!(tool(&app, "connect_revoke", json!({"agent": "Helper"})).await.unwrap(), json!({"revoked": 1}));
    assert_eq!(tool(&app, "connect_list", json!({})).await.unwrap(), json!({"keys": []}));
    let all = tool(&app, "connect_list", json!({"include_revoked": true})).await.unwrap();
    assert_eq!(all["keys"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn delivery_to_an_agent_that_can_sign_in() {
    let app = app(json!({}));
    let made = tool(&app, "connect_code", json!({"agent": "codex", "deliver": true})).await.unwrap();
    let id = made["key_id"].as_str().unwrap();
    assert_eq!(made["secret"], format!("pairing:{id}"));
    assert_eq!((&made["next"]["by"], &made["next"]["secret"]), (&json!("you"), &made["secret"]));
    assert!(made.get("code").is_none() && !made.to_string().contains("crabwire_"));
    assert_eq!(claims::waiting_for(&app, "codex").unwrap(), [format!("pairing:{id}")]);
    tool(&app, "connect_revoke", json!({"key_id": id})).await.unwrap();
    assert!(claims::waiting_for(&app, "codex").unwrap().is_empty(), "revoked keys are not handed out");
    let made = tool(&app, "connect_code", json!({"agent": "stranger", "deliver": true})).await.unwrap();
    assert!(made["code"].is_string());
}

#[tokio::test]
async fn an_agent_that_may_not_collect_gets_a_code() {
    let limited = |tools: Value| json!({"auth": {"key_tools": tools}});
    let stored = app(json!({}));
    let patch = json!({"tools": ["send"]});
    access::change(&stored, &owner(), "codex", patch.as_object().unwrap()).unwrap();
    for app in [stored, app(limited(json!({"CODEX": ["send"]}))), app(limited(json!({"codex": "send"})))] {
        let made = tool(&app, "connect_code", json!({"agent": "codex", "deliver": true})).await.unwrap();
        assert!(made["code"].is_string(), "{made}");
        assert!(keys(&app, true).unwrap().is_empty());
    }
    let allowed = app(limited(json!({"codex": "secrets_get"})));
    assert!(
        tool(&allowed, "connect_code", json!({"agent": "codex", "deliver": true})).await.unwrap()["key_id"].is_string()
    );
}

#[tokio::test]
async fn an_agent_asks_and_the_owner_approves() {
    let app = app(json!({}));
    let body = json!({"agent": "claude-code", "client": "<channel>", "project": null}).to_string();
    let asked = call(&app, "POST", "/connect/register", &[], &body).await.json();
    assert_eq!(asked["expires_in_s"], 1800);
    let poll_path = asked["poll_url"].as_str().unwrap().strip_prefix(BASE).unwrap().to_string();
    let id = poll_path.strip_prefix("/connect/register/").unwrap();
    assert!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)));
    let bearer = format!("Bearer {}", asked["poll_token"].as_str().unwrap());
    let poll = async || {
        let res = call(&app, "GET", &poll_path, &[("authorization", &bearer)], "").await;
        (res.status, res.json())
    };
    assert_eq!(poll().await, (202, json!({"status": "pending"})));
    for auth in ["Bearer wrong", ""] {
        let res = call(&app, "GET", &poll_path, &[("authorization", auth)], "").await;
        assert_eq!((res.status, &res.json()["error"]), (404, &json!("not_found")));
    }
    let claim = asked["approve_link"].as_str().unwrap().strip_prefix(BASE).unwrap().to_string();
    let (cookie, csrf) = sign_in(&app).await;
    let headers = [("cookie", cookie.as_str())];
    let page = call(&app, "GET", &claim, &headers, "").await.text;
    assert!(page.contains("agent:claude-code") && page.contains("&lt;channel&gt;") && page.contains("Approve"));
    let form = format!("token=approve&csrf={csrf}");
    assert_eq!(call(&app, "POST", &claim, &headers, &form).await.status, 200);
    assert_eq!(call(&app, "POST", &claim, &headers, &form).await.status, 410);

    let (status, got) = poll().await;
    assert_eq!((status, &got["status"]), (200, &json!("approved")));
    let key = redeem_code(&app, got["code"].as_str().unwrap()).await.json();
    assert_eq!((&key["agent"], &key["client"]), (&json!("claude-code"), &json!("<channel>")));
    assert_eq!(poll().await, (410, json!({"status": "used"})));
}

#[tokio::test]
async fn requests_expire_and_are_checked() {
    let app = app(json!({}));
    for body in ["", "[]", "{}", "{\"agent\":\"slack\"}", "{\"agent\":\"a\",\"client\":7}"] {
        let res = call(&app, "POST", "/connect/register", &[], body).await;
        assert_eq!((res.status, &res.json()["error"]), (400, &json!("invalid_request")), "{body}");
    }
    let set = |column: &str, value: f64| {
        let sql = format!("UPDATE pair_requests SET {column}=?1");
        app.store.with(|c| Ok(c.execute(&sql, [value])?)).unwrap();
    };
    let asked = call(&app, "POST", "/connect/register", &[], "{\"agent\":\"a\"}").await.json();
    let id = asked["poll_url"].as_str().unwrap().rsplit('/').next().unwrap();
    let token = asked["poll_token"].as_str().unwrap();
    set("expires_at", util::now() - 1.0);
    assert!(matches!(check_request(&app, id, token).unwrap(), Poll::Expired));
    assert!(approve_request(&app, &json!({"request": id})).is_err());
    set("approved_at", util::now() - REQUEST_LIFE + 60.0);
    let Poll::Approved(code) = check_request(&app, id, token).unwrap() else { panic!("approved in time") };
    assert_eq!(redeem_code(&app, &code).await.status, 200);
    app.store.with(|c| Ok(c.execute("UPDATE pair_requests SET collected_at=NULL", [])?)).unwrap();
    set("approved_at", util::now() - REQUEST_LIFE - 1.0);
    assert!(matches!(check_request(&app, id, token).unwrap(), Poll::Expired));
}

#[tokio::test]
async fn the_owner_form_shows_a_code_once() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let headers = [("cookie", cookie.as_str()), ("origin", BASE)];
    assert_eq!(call(&app, "POST", "/pairing/code", &headers, "agent=helper").await.status, 403);
    let bearer = [("authorization", &*format!("Bearer {OWNER_KEY}"))];
    assert_eq!(call(&app, "POST", "/pairing/code", &bearer, "agent=helper").await.status, 401);
    let page = call(&app, "POST", "/pairing/code", &headers, &format!("agent=helper&project=&csrf={csrf}")).await;
    let code = page.text.split("<code>").nth(1).unwrap().split('<').next().unwrap();
    assert_eq!(redeem_code(&app, code).await.status, 200);
    let page = call(&app, "POST", "/pairing/code", &headers, &format!("agent=codex&deliver=1&csrf={csrf}")).await.text;
    assert!(page.contains("pairing:ak_") && !page.contains("crabwire_"));
    let bad = call(&app, "POST", "/pairing/code", &headers, &format!("agent=slack&csrf={csrf}")).await;
    assert_eq!(bad.status, 400);
}

#[tokio::test]
async fn renames_move_keys_codes_grants_and_secrets() {
    let app = app(json!({
        "auth": {"scoped_agents": ["fixed_one"]},
        "blocks": {"github": {"enabled": false, "spaces": [{"agent": "robot"}]}},
        "routes": {"x": "agent:routed"},
    }));
    let (id, token) = issue(&app, "helper", None, None, "owner").unwrap();
    let pending = code(&app, "helper").await;
    claims::deliver_to_agent(&app, "helper", "A", "v").unwrap();
    let rename = async |old: &str, new: &str| tool(&app, "agent_rename", json!({"old": old, "new": new})).await;
    assert_eq!(rename("helper", "helper-two").await.unwrap(), json!({"old": "helper", "new": "helper-two", "keys": 1}));
    let key = lookup(&app, &token).unwrap().unwrap();
    assert_eq!(
        (key.id, key.agent.as_str(), key.grants),
        (id, "helper-two", vec!["agent:helper-two".to_string(), "*".into()])
    );
    assert_eq!(redeem_code(&app, &pending).await.json()["agent"], "helper-two");
    assert_eq!(claims::waiting_for(&app, "helper-two").unwrap(), ["A"]);

    issue(&app, "other", None, None, "owner").unwrap();
    for (old, new) in [
        ("other", "helper-two"),
        ("other", "other"),
        ("other", "slack"),
        ("other", "codex"),
        ("other", "fixed-one"),
        ("codex", "codex-laptop"),
        ("fixed-one", "free"),
        ("robot", "free"),
        ("routed", "free"),
        ("nobody", "free"),
    ] {
        assert!(rename(old, new).await.is_err(), "{old} -> {new}");
    }
}

#[tokio::test]
async fn renames_move_rights_and_what_the_agent_left() {
    let app = app(json!({}));
    let (id, token) = issue(&app, "helper", None, None, "owner").unwrap();
    issue(&app, "other", None, None, "owner").unwrap();
    let limit = |agent: &str, patch: Value| access::change(&app, &owner(), agent, patch.as_object().unwrap()).unwrap();
    limit("helper", json!({"tools": ["send", "inbox"]}));
    limit("other", json!({"targets": ["agent:helper", "helper", "slack:C1"], "scopes": ["agent:helper", "general"]}));
    access::saw_third_party(&app, "helper");
    let before = access::authenticate(&app, &token).unwrap().unwrap();
    let file = files::store(&app, "helper", "a.txt", None, b"a").unwrap();

    tool(&app, "agent_rename", json!({"old": "helper", "new": "aide"})).await.unwrap();
    let other = access::describe(&app, "other").unwrap();
    assert_eq!(other["targets"], json!(["agent:aide", "aide", "slack:C1"]));
    assert_eq!(other["scopes"], json!(["agent:aide", "general"]));
    let now = access::current(&app, &before).unwrap().unwrap();
    assert_eq!((now.agent.as_str(), now.trust), ("aide", Trust::Agent));
    assert_eq!(now.limits.tools, Some(vec!["send".to_string(), "inbox".into()]));
    assert_eq!(files::prepare(&app, &now, &[json!({"id": file.id})]).unwrap()[0].id, file.id);
    assert!(access::describe(&app, "helper").unwrap()["tools"].is_null());

    limit("aide", json!({"tools": null}));
    assert!(access::current(&app, &before).unwrap().unwrap().limits.tools.is_none(), "rights as they are now");
    tool(&app, "connect_revoke", json!({"key_id": id})).await.unwrap();
    issue(&app, "aide", None, None, "owner").unwrap();
    assert!(access::current(&app, &before).unwrap().is_none(), "another key of the same agent does not count");
}

#[tokio::test]
async fn project_renames_and_grant_removal() {
    let app = app(json!({}));
    let project = async |tool: &str, args: Value| projects::call(&app, &owner(), tool, args).await.unwrap();
    project("project_create", json!({"slug": "old", "name": "Old"})).await;
    let scopes = json!({"scopes": ["project:old", "general"]});
    access::change(&app, &owner(), "helper", scopes.as_object().unwrap()).unwrap();
    let to = Grantee { agent: "helper".into(), project: Some("old".into()), client: None };
    let grants = grants(&app, &to).unwrap();
    let (id, token) = app.store.tx(|tx| insert_key(tx, &to, &grants, "owner")).unwrap();
    project("project_update", json!({"slug": "old", "new_slug": "new"})).await;
    assert_eq!(access::describe(&app, "helper").unwrap()["scopes"], json!(["project:new", "general"]));
    let key = lookup(&app, &token).unwrap().unwrap();
    assert_eq!((key.project.as_deref(), &key.grants[1]), (Some("new"), &"project:new".to_string()));
    let left = vec!["agent:helper".to_string()];
    assert_eq!(remove_grant(&app, &owner(), &id, "project:new").unwrap(), Some((left.clone(), true)));
    assert_eq!(remove_grant(&app, &owner(), &id, "project:new").unwrap(), Some((left, false)));
    assert_eq!(remove_grant(&app, &owner(), "ak_no", "general").unwrap(), None);
}

#[tokio::test]
async fn a_code_read_before_a_project_rename_is_read_again() {
    let app = app(json!({}));
    let project = async |tool: &str, args: Value| projects::call(&app, &owner(), tool, args).await.unwrap();
    project("project_create", json!({"slug": "old", "name": "Old"})).await;
    let made = tool(&app, "connect_code", json!({"agent": "helper", "project": "old"})).await.unwrap();
    let code = made["code"].as_str().unwrap();
    let hash = util::sha256_hex(normalise_code(code));
    let (to, by) = read_code(&app, &hash).unwrap().unwrap();
    let before = grants(&app, &to).unwrap();
    project("project_update", json!({"slug": "old", "new_slug": "new"})).await;
    assert!(use_code(&app, &hash, &to, &before, &by).unwrap().is_none());
    let (to, _, token) = redeem(&app, code).unwrap().unwrap();
    assert_eq!(to.project.as_deref(), Some("new"));
    assert_eq!(lookup(&app, &token).unwrap().unwrap().grants, ["agent:helper", "project:new"]);
}

#[tokio::test]
async fn a_renamed_agent_keeps_its_rules_and_choices() {
    let app = app(json!({"visibility": {"resources": {"target:fixed": "private"}}}));
    issue(&app, "helper", None, None, "owner").unwrap();
    issue(&app, "fixed", None, None, "owner").unwrap();
    let rename = async |old: &str, new: &str| tool(&app, "agent_rename", json!({"old": old, "new": new})).await;
    assert_eq!(rename("fixed", "free").await.unwrap_err().status, 409);

    for resource in ["target:helper", "target:agent:helper", "memory:agent:helper"] {
        visibility::put(&app, resource, Some(json!("shared"))).unwrap();
    }
    let origin = r#"{"block":"chat","target_address":"agent:helper"}"#;
    app.store
        .with(|c| {
            Ok(c.execute_batch(&format!(
                r#"INSERT INTO mode_restrictions VALUES ('h_1','helper','assist','[]',NULL,9e9);
                INSERT INTO mode_overrides VALUES ('chat','home','C1','assist',NULL,NULL,'agent:helper',0,'x');
                INSERT INTO mode_events VALUES (1,'chat','home','C1',0,'helper','','{{}}',0,NULL);
                INSERT INTO mode_digests VALUES ('chat','home',0,'helper','','h_2',1,'C1','[]');
                INSERT INTO chat_mains VALUES ('chat','home','C1','agent:helper',0);
                INSERT INTO chat_threads VALUES ('chat','home','C1','T1','agent:helper',NULL,0);
                INSERT INTO chat_posts VALUES ('chat','home','C1','p1','T1','agent:helper',NULL,0);
                INSERT INTO chat_rolling VALUES ('chat|home|C1||agent:helper','h_3',0), ('passive|chat|home|helper','h_4',0),
                    ('chat|home|C1||agent:helper-x','h_5',0);
                INSERT INTO conversations (handle, owner, destination, status, open, origin, sender, data, created_at,
                    updated_at) VALUES ('h_3','helper','mailbox','delivered',1,'{origin}','{{}}','{{}}',0,0);
                INSERT INTO delivery_log VALUES ('w1','message','helper','owner',NULL,'x',0);
                INSERT INTO claude_registrations (id, code, block, name, routine_id, requested_by, created_at, expires_at)
                    VALUES ('r1','c1','claude-routine','web','trig_1','helper',0,9e9);
                INSERT INTO claude_routines VALUES ('claude-routine','web','trig_1','helper',NULL,NULL,x'00','helper',0);
                INSERT INTO github_deliveries (id, at, repo, handle, event, bound) VALUES
                    ('d1',0,'o/r','h_6','{{}}','["agent:helper",null]');"#
            ))?)
        })
        .unwrap();
    rename("helper", "worker").await.unwrap();

    let names: Vec<String> = visibility::overrides(&app).unwrap().into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["memory:agent:worker", "target:agent:worker", "target:worker"]);
    for (sql, want) in [
        ("SELECT agent FROM mode_restrictions", "worker"),
        ("SELECT target FROM mode_overrides", "agent:worker"),
        ("SELECT agent FROM mode_events", "worker"),
        ("SELECT agent FROM mode_digests", "worker"),
        ("SELECT target FROM chat_mains", "agent:worker"),
        ("SELECT target FROM chat_threads", "agent:worker"),
        ("SELECT target FROM chat_posts", "agent:worker"),
        ("SELECT key FROM chat_rolling WHERE handle='h_3'", "chat|home|C1||agent:worker"),
        ("SELECT key FROM chat_rolling WHERE handle='h_4'", "passive|chat|home|worker"),
        ("SELECT key FROM chat_rolling WHERE handle='h_5'", "chat|home|C1||agent:helper-x"),
        ("SELECT json_extract(origin, '$.target_address') FROM conversations", "agent:worker"),
        ("SELECT agent FROM delivery_log", "worker"),
        ("SELECT requested_by FROM claude_registrations", "worker"),
        ("SELECT agent || ' ' || created_by FROM claude_routines", "worker worker"),
        ("SELECT bound FROM github_deliveries", "[\"agent:worker\",null]"),
    ] {
        let got: String = app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap();
        assert_eq!(got, want, "{sql}");
    }
}
