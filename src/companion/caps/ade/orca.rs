//! Orca workspaces and chats. Answers come through the agents' hooks or their own connection to crabwire.

use super::{Answer, Driver, Fault, target};
use crate::{
    Result,
    companion::caps::{
        data, fail,
        proc::{Env, Spec, run_json},
        shared::{Prompt, Session, unexpected, valid_session},
    },
    util,
};
use serde_json::Value;

const ID: &str = "orca";
const PROGRAM: &str = if cfg!(target_os = "linux") { "orca-ide" } else { "orca" };

pub struct Orca {
    env: Env,
}

/// What a session id stands for.
enum Place {
    Repo { id: String, agent: String },
    Chat(String),
}

impl Orca {
    pub fn new(env: &Env) -> Self {
        Self { env: env.clone() }
    }

    async fn call(&self, args: &[&str], seconds: f64) -> Result<Value> {
        let program = self.env.which(PROGRAM).ok_or_else(|| fail("Orca is not installed."))?;
        let env = self.env.child(&["ORCA_ENVIRONMENT", "ORCA_TERMINAL_HANDLE"]);
        let spec = Spec::new(program, args).env(env).timeout(seconds);
        let mut reply = run_json(spec, "Orca could not do this. Is it running?").await?;
        if reply["ok"] == true { Ok(reply["result"].take()) } else { Err(fail("Orca refused the request.")) }
    }

    async fn places(&self) -> Result<Vec<(Session, Place)>> {
        let (repos, installed, agents) = tokio::try_join!(
            self.call(&["repo", "list", "--json"], 3.0),
            self.call(&["agent", "installed", "--json"], 3.0),
            self.call(&["agent", "list", "--json"], 3.0),
        )?;
        let rows = |v: &Value, key: &str| -> Result<Vec<Value>> {
            let rows = if v.is_array() { v.as_array() } else { v[key].as_array() };
            rows.cloned().ok_or_else(|| unexpected("Orca"))
        };
        let installed = rows(&installed, "agents")?;
        let agent = installed.iter().find(|a| a["default"] == true).and_then(|a| a["id"].as_str());
        let mut out = vec![];
        for repo in rows(&repos, "repos")? {
            let (Some(id), Some(agent)) = (repo["id"].as_str(), agent) else { continue };
            let local = ["connectionId", "executionHostId", "sshTargetId"]
                .iter()
                .all(|k| repo[*k].is_null() || repo[*k] == "local");
            if !local || repo["kind"].as_str().is_some_and(|k| k != "git") || !repo["hiddenAt"].is_null() {
                continue;
            }
            let start = format!("start-{}", &util::sha256_hex(id)[..32]);
            let path = repo["path"].as_str().unwrap_or_default();
            let name = repo["displayName"].as_str().or(repo["name"].as_str()).unwrap_or(path);
            let session = Session::new(ID, &start, ID, "idle").name(name).dir(path).detail("Starts a new workspace");
            out.push((session, Place::Repo { id: id.into(), agent: agent.into() }));
        }
        for row in rows(&agents, "agents")? {
            let text = |keys: &[&str]| keys.iter().find_map(|k| data::text_at(&row, k)).unwrap_or_default();
            // Terminal agents refuse messages sent this way.
            if !["chat", "native-chat", "structured"].contains(&text(&["kind", "surface", "type"]).as_str()) {
                continue;
            }
            let id = text(&["orcaSessionId", "sessionId", "id"]);
            let chat = format!("chat-{}", id.trim_start_matches("orca_session_id:"));
            if !valid_session(&chat) {
                continue;
            }
            let state = match text(&["state", "status"]).as_str() {
                "working" => "working",
                "idle" => "idle",
                "done" => "done",
                "blocked" | "waiting" => "blocked",
                _ => "unknown",
            };
            let session = Session::new(ID, &chat, ID, state).name(&text(&["title", "name"])).dir(&text(&[
                "worktreePath",
                "cwd",
                "worktree.path",
            ]));
            let id = format!("orca_session_id:{}", &chat["chat-".len()..]);
            out.push((session, Place::Chat(id)));
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl Driver for Orca {
    fn name(&self) -> &str {
        ID
    }

    async fn installed(&self) -> bool {
        self.env.which(PROGRAM).is_some()
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        Ok(self.places().await?.into_iter().map(|p| p.0).collect())
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let places = self.places().await?;
        let sessions: Vec<Session> = places.iter().map(|p| p.0.clone()).collect();
        target(&sessions, prompt, &[])?;
        let place = places.into_iter().find(|p| p.0.session == prompt.session).map(|p| p.1);
        match place {
            Some(Place::Repo { id, agent }) => {
                let repo = format!("--repo=id:{id}");
                let name = format!("--name=crabwire-{}", hex::encode(util::random_bytes::<4>()));
                let (agent, text) = (format!("--agent={agent}"), format!("--prompt={}", prompt.text));
                let args = ["worktree", "create", &repo, &name, &agent, "--setup", "skip", &text, "--json"];
                // Creating a checkout takes longer than the server waits.
                let (env, args) = (self.env.clone(), args.map(String::from));
                return super::begin(async move {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    Orca { env }.call(&args, 120.0).await.map(|_| String::new())
                })
                .await;
            }
            Some(Place::Chat(id)) => {
                self.call(&["agent", "send", "--json", "--", &id, &prompt.text], 8.0).await?;
            }
            None => {}
        }
        Ok(Answer::Unknown)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;

    const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
a = sys.argv[1:]
result = {}
if a[:2] == ["repo", "list"]:
    result = {"repos": [{"id": "r1", "displayName": "web", "path": "/a/web", "kind": "git"},
        {"id": "r2", "path": "/a/notes", "kind": "folder"}, {"id": "r3", "path": "/a/far", "executionHostId": "ssh1"}]}
elif a[:2] == ["agent", "installed"]: result = {"agents": [{"id": "codex"}, {"id": "claude", "default": True}]}
elif a[:2] == ["agent", "list"]:
    result = {"agents": [{"kind": "chat", "id": "orca_session_id:c1", "state": "done", "title": "talk"},
        {"kind": "terminal", "id": "orca_session_id:c2", "state": "idle"}]}
else: open(os.environ["HOME"] + "/calls", "a").write(json.dumps(a) + "\n")
print(json.dumps({"ok": True, "result": result}))
"#;

    #[tokio::test]
    async fn workspaces_and_chats_take_messages() {
        let bed = Bed::new();
        bed.program(PROGRAM, FAKE);
        let orca = Orca::new(&bed.env(&[]));
        let sessions = orca.list().await.unwrap();
        let start = format!("start-{}", &util::sha256_hex("r1")[..32]);
        let ids: Vec<&str> = sessions.iter().map(|s| s.session.as_str()).collect();
        assert_eq!(ids, [start.as_str(), "chat-c1"]);
        for session in ids {
            let prompt = Prompt { session: session.into(), text: "--go".into(), ..Prompt::default() };
            if let Answer::Later(done) = orca.prompt(&prompt).await.unwrap() {
                assert_eq!(done.await.as_deref(), Some(""));
            }
        }
        let calls: Vec<Vec<String>> = bed.read("calls").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(calls[0][..3], ["worktree", "create", "--repo=id:r1"]);
        assert_eq!(calls[0][4..], ["--agent=claude", "--setup", "skip", "--prompt=--go", "--json"]);
        assert_eq!(calls[1], ["agent", "send", "--json", "--", "orca_session_id:c1", "--go"]);
    }
}
