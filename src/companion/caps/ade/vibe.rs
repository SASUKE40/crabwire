//! Vibe Kanban, through the MCP server it installs.

use super::{Answer, Driver, Fault, target};
use crate::{
    Result,
    companion::caps::{
        fail,
        proc::Env,
        rpc::{Notes, Peer, refuse_all},
        shared::{Prompt, Session, unexpected, unreachable, valid_uuid},
    },
};
use futures::future::join_all;
use serde_json::{Value, json};
use std::time::Duration;

const NAME: &str = "Vibe Kanban";
const ID: &str = "vibe-kanban";
const PROGRAM: &str = "vibe-kanban-mcp";
const CALL: Duration = Duration::from_secs(3);
/// Starting a workspace checks out a branch.
const START: Duration = Duration::from_secs(8);

pub struct Vibe {
    env: Env,
}

struct Client {
    peer: Peer,
    _notes: Notes,
}

/// Its sessions have plain UUIDs as ids.
pub fn is_session(id: &str) -> bool {
    valid_uuid(id)
}

impl Client {
    /// Calls a tool and returns its data, which is structured or JSON in a text block.
    async fn tool(&self, name: &str, arguments: Value, limit: Duration) -> Result<Value> {
        let call = json!({"name": name, "arguments": arguments});
        let mut reply = self.peer.call("tools/call", call, limit).await.map_err(|_| unreachable(NAME))?;
        if reply["isError"] == true {
            return Err(fail("Vibe Kanban refused the request."));
        }
        if !reply["structuredContent"].is_null() {
            return Ok(reply["structuredContent"].take());
        }
        let text = reply["content"].as_array().into_iter().flatten().find_map(|c| c["text"].as_str());
        text.and_then(|t| serde_json::from_str(t).ok()).ok_or_else(|| unexpected(NAME))
    }

    async fn sessions(&self) -> Result<Vec<Session>> {
        let (workspaces, repos) = tokio::try_join!(
            self.tool("list_workspaces", json!({"archived": false}), CALL),
            self.tool("list_repos", json!({}), CALL),
        )?;
        let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
        let mut out = vec![];
        for repo in rows(&repos, "repos").iter().filter(|r| valid_uuid(&text(r, "id"))) {
            let id = format!("start-{}", text(repo, "id"));
            let session = Session::new(ID, &id, ID, "idle").name(&text(repo, "name")).dir(&text(repo, "path"));
            out.push(session.detail("Starts a new workspace"));
        }
        let of_workspace = |workspace: &Value| {
            let (id, name) = (text(workspace, "id"), text(workspace, "name"));
            async move { (name, self.tool("list_sessions", json!({"workspace_id": id}), CALL).await) }
        };
        for (workspace, sessions) in join_all(rows(&workspaces, "workspaces").iter().take(32).map(of_workspace)).await {
            for row in rows(&sessions?, "sessions").iter().filter(|r| valid_uuid(&text(r, "id"))) {
                let state = match row["status"].as_str() {
                    Some("running") => "working",
                    // It queues nothing, but refuses by itself when a session is busy.
                    _ => "idle",
                };
                let session = Session::new(ID, &text(row, "id"), ID, state).name(&workspace);
                out.push(session.detail(&text(row, "executor")));
            }
        }
        Ok(out)
    }
}

fn rows(listing: &Value, key: &str) -> Vec<Value> {
    listing.as_array().or(listing[key].as_array()).cloned().unwrap_or_default()
}

impl Vibe {
    pub fn new(env: &Env) -> Self {
        Self { env: env.clone() }
    }

    async fn connect(&self) -> Result<Client, Fault> {
        let program = self.env.which(PROGRAM).ok_or_else(|| fail("Vibe Kanban is not installed."))?;
        let env = self.env.child(&["BACKEND_PORT", "HOST", "PORT", "VIBE_BACKEND_URL"]);
        let down = |_| unreachable(NAME);
        let (peer, notes) = Peer::stdio(&program, &[], &env, refuse_all).map_err(|_| unreachable(NAME))?;
        let hello = json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "crabwire", "version": env!("CARGO_PKG_VERSION")},
        });
        peer.call("initialize", hello, CALL).await.map_err(down)?;
        peer.notify("notifications/initialized", json!({}));
        Ok(Client { peer, _notes: notes })
    }
}

#[async_trait::async_trait]
impl Driver for Vibe {
    fn name(&self) -> &str {
        ID
    }

    async fn installed(&self) -> bool {
        self.env.which(PROGRAM).is_some()
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        Ok(self.connect().await?.sessions().await?)
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let client = self.connect().await?;
        target(&client.sessions().await?, prompt, &[])?;
        match prompt.session.strip_prefix("start-") {
            Some(repo) => {
                let title: String = prompt.text.lines().next().unwrap_or_default().chars().take(60).collect();
                let start = json!({
                    "name": if title.trim().is_empty() { "crabwire" } else { title.trim() }, "executor": "claude-code",
                    "repositories": [{"repo_id": repo, "branch": "main"}], "prompt": prompt.text,
                });
                client.tool("start_workspace", start, START).await?;
            }
            None => {
                let run = json!({"session_id": prompt.session, "prompt": prompt.text});
                client.tool("run_session_prompt", run, START).await?;
            }
        }
        Ok(Answer::Unknown)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;

    const REPO: &str = "987fcdeb-51a2-3d4e-b678-426614174001";
    const SESSION: &str = "123e4567-e89b-12d3-a456-426614174000";
    const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
REPO, SESSION = "987fcdeb-51a2-3d4e-b678-426614174001", "123e4567-e89b-12d3-a456-426614174000"
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    name = m["params"].get("name"); args = m["params"].get("arguments")
    data = {"list_repos": {"repos": [{"id": REPO, "name": "web"}]},
        "list_workspaces": {"workspaces": [{"id": "w1", "name": "login"}]},
        "list_sessions": {"sessions": [{"id": SESSION, "executor": "CODEX"}]}}.get(name)
    if m["method"] == "tools/call" and data is None:
        open(os.environ["HOME"] + "/calls", "a").write(json.dumps([name, args]) + "\n"); data = {}
    result = {"content": [{"type": "text", "text": json.dumps(data)}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": result}), flush=True)
"#;

    #[tokio::test]
    async fn sessions_run_and_repositories_start_workspaces() {
        let bed = Bed::new();
        bed.program(PROGRAM, FAKE);
        let vibe = Vibe::new(&bed.env(&[]));
        let start = format!("start-{REPO}");
        let ids: Vec<String> = vibe.list().await.unwrap().into_iter().map(|s| s.session).collect();
        assert_eq!(ids, [start.as_str(), SESSION]);
        for session in &ids {
            let prompt = Prompt { session: session.clone(), text: "Fix it\nnow".into(), ..Prompt::default() };
            assert!(matches!(vibe.prompt(&prompt).await, Ok(Answer::Unknown)));
        }
        let calls: Vec<Value> = bed.read("calls").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(calls[0][0], "start_workspace");
        assert_eq!(calls[0][1]["repositories"], json!([{"repo_id": REPO, "branch": "main"}]));
        assert_eq!(calls[0][1]["name"], "Fix it");
        assert_eq!(calls[1], json!(["run_session_prompt", {"session_id": SESSION, "prompt": "Fix it\nnow"}]));
    }
}
