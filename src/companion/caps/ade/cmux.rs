//! cmux over its control socket.

use super::{Answer, Driver, Fault, target};
use crate::{
    Error,
    companion::caps::{
        fail,
        proc::Env,
        rpc::{self, Lines},
        shared::{Marked, Prompt, Session, unexpected, unreachable, valid_session},
    },
};
use futures::FutureExt;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

const NAME: &str = "cmux";
const CALL: Duration = Duration::from_secs(3);
const POLL_MS: u64 = 15_000;

pub struct Cmux {
    socket: PathBuf,
    own: Option<String>,
}

fn down() -> Fault {
    Fault::Down(unreachable(NAME))
}

/// One request on an open connection.
async fn call(lines: &mut Lines, method: &str, params: Value, limit: Duration) -> Result<Value, Error> {
    let request = json!({"id": "crabwire", "method": method, "params": params});
    let mut reply = lines.exchange(&request, limit).await.map_err(|_| unreachable(NAME))?;
    if reply["id"] != "crabwire" {
        return Err(unexpected(NAME));
    }
    if reply["ok"] == true { Ok(reply["result"].take()) } else { Err(fail("cmux refused the request.")) }
}

impl Cmux {
    pub fn new(env: &Env) -> Self {
        let socket = rpc::socket_path(env, "CMUX_SOCKET_PATH", || "/tmp/cmux.sock".into());
        Self { socket, own: env.get("CMUX_SURFACE_ID").map(Into::into) }
    }

    async fn open(&self) -> Result<Lines, Fault> {
        Lines::open(&self.socket).await.map_err(|_| down())
    }

    async fn sessions(&self, lines: &mut Lines) -> Result<Vec<Session>, Error> {
        let workspaces = call(lines, "workspace.list", json!({}), CALL).await?;
        let mut out = vec![];
        for workspace in rows(&workspaces, "workspaces") {
            let Some(id) = workspace["id"].as_str() else { continue };
            let surfaces = call(lines, "surface.list", json!({"workspace_id": id}), CALL).await?;
            for surface in rows(&surfaces, "surfaces") {
                let Some(id) = surface["id"].as_str().filter(|id| valid_session(id)) else { continue };
                if surface["type"].as_str().is_some_and(|t| t != "terminal") || self.own.as_deref() == Some(id) {
                    continue;
                }
                let state = call(lines, "surface.input_state", json!({"surface_id": id}), CALL).await?;
                if state["terminal"] == false || state["agent"] != true {
                    continue;
                }
                let title = surface["title"].as_str().or(workspace["title"].as_str()).unwrap_or_default();
                let dir = [&surface["cwd"], &workspace["current_directory"], &workspace["cwd"]];
                let dir = dir.into_iter().find_map(Value::as_str).unwrap_or_default();
                out.push(Session::new(NAME, id, NAME, lifecycle(&state)).name(title).dir(dir));
            }
        }
        Ok(out)
    }
}

/// The first 32 rows of a listing.
fn rows<'a>(listing: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    listing[key].as_array().into_iter().flatten().take(32)
}

fn lifecycle(state: &Value) -> &'static str {
    match state["lifecycle"].as_str() {
        Some("running") => "working",
        Some("idle") => "idle",
        Some("needsInput") => "blocked",
        _ => "unknown",
    }
}

#[async_trait::async_trait]
impl Driver for Cmux {
    fn name(&self) -> &str {
        NAME
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        let mut lines = self.open().await?;
        Ok(self.sessions(&mut lines).await?)
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let mut lines = self.open().await?;
        target(&self.sessions(&mut lines).await?, prompt, &[])?;
        let surface = prompt.session.clone();
        // Looked at again right before typing.
        let state = call(&mut lines, "surface.input_state", json!({"surface_id": surface}), CALL).await?;
        if lifecycle(&state) != "idle" || state["state"] != "empty" || state["blocks_typing"] != false {
            return Err(fail("Someone is typing in this session, or it waits for an answer there.").into());
        }
        let marked = Marked::new();
        let paste = json!({"surface_id": surface, "text": marked.request(&prompt.text), "submit_key": "return"});
        call(&mut lines, "terminal.paste", paste, CALL).await?;
        let socket = self.socket.clone();
        Ok(Answer::Later(async move { watch(socket, Some(lines), &surface, &marked).await }.boxed()))
    }

    async fn create(&self, cwd: &str, provider: &str) -> Result<Session, Fault> {
        if !["claude", "codex"].contains(&provider) {
            return Err(fail("Pass claude or codex as the provider.").into());
        }
        let mut lines = self.open().await?;
        let params = json!({"cwd": cwd, "initial_command": provider, "focus": false});
        let created = call(&mut lines, "workspace.create", params, CALL).await?;
        let workspace = created["workspace_id"].as_str().or(created["workspace"]["id"].as_str());
        let workspace = workspace.ok_or_else(|| unexpected(NAME))?;
        let mut surface = created["surface_id"].as_str().map(String::from);
        if surface.is_none() {
            let surfaces = call(&mut lines, "surface.list", json!({"workspace_id": workspace}), CALL).await?;
            surface = rows(&surfaces, "surfaces").find_map(|s| s["id"].as_str()).map(String::from);
        }
        let surface = surface.filter(|id| valid_session(id)).ok_or_else(|| unexpected(NAME))?;
        Ok(Session::new(NAME, &surface, NAME, "unknown").dir(cwd))
    }
}

/// Waits for text changes until the marked answer is on screen.
async fn watch(socket: PathBuf, mut lines: Option<Lines>, surface: &str, marked: &Marked) -> Option<String> {
    let mut revision = Value::Null;
    loop {
        let mut connection = match lines.take() {
            Some(connection) => connection,
            None => {
                tokio::time::sleep(CALL).await;
                let Ok(connection) = Lines::open(&socket).await else { continue };
                connection
            }
        };
        loop {
            let mut params = json!({"surface_id": surface, "scrollback": true, "timeout_ms": POLL_MS});
            if !revision.is_null() {
                params["after_revision"] = revision.clone();
            }
            let limit = Duration::from_millis(POLL_MS) + CALL;
            let Ok(screen) = call(&mut connection, "surface.wait_text_change", params, limit).await else { break };
            if let Some(answer) = screen["text"].as_str().and_then(|t| marked.find(t)) {
                return Some(answer);
            }
            if screen["revision"].is_null() || (screen["revision"] == revision && screen["changed"] != false) {
                tokio::time::sleep(CALL).await;
            }
            revision = screen["revision"].clone();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, serve_lines};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn the_marked_answer_is_read_from_the_terminal() {
        let bed = Bed::new();
        let socket = bed.path("cmux.sock");
        let pasted = Arc::new(Mutex::new(String::new()));
        let seen = pasted.clone();
        serve_lines(&socket, move |request, out| {
            let p = &request["params"];
            let result = match request["method"].as_str().unwrap() {
                "workspace.list" => {
                    json!({"workspaces": [{"id": "w1", "title": "work", "current_directory": "/a/repo"}]})
                }
                "surface.list" => json!({"surfaces": [
                    {"id": "s1", "type": "terminal"}, {"id": "me", "type": "terminal"}, {"id": "b1", "type": "browser"},
                    {"id": "s2", "type": "terminal"}, {"id": "s3", "type": "terminal"}]}),
                "surface.input_state" => match p["surface_id"].as_str().unwrap() {
                    "s1" => json!({"state": "empty", "agent": true, "lifecycle": "idle", "blocks_typing": false}),
                    "s2" => json!({"state": "draft", "agent": true, "lifecycle": "idle", "blocks_typing": true}),
                    _ => json!({"state": "unknown", "agent": false}),
                },
                "terminal.paste" => {
                    assert_eq!(p["submit_key"], "return");
                    *seen.lock().unwrap() = p["text"].as_str().unwrap().into();
                    json!({})
                }
                "surface.wait_text_change" => {
                    let text = seen.lock().unwrap().clone();
                    if p["after_revision"].is_null() {
                        json!({"text": text, "revision": 1, "changed": true})
                    } else {
                        let id = text.split("CRABWIRE-").nth(1).unwrap().split('-').next().unwrap();
                        json!({"text": format!("{text}\nCRABWIRE-{id}-START\ndone\nCRABWIRE-{id}-END\n"), "revision": 2})
                    }
                }
                "workspace.create" => {
                    assert_eq!((&p["cwd"], &p["initial_command"]), (&json!("/a/new"), &json!("codex")));
                    json!({"workspace_id": "w2", "surface_id": "s9"})
                }
                other => panic!("{other}"),
            };
            out.send(json!({"id": request["id"], "ok": true, "result": result})).unwrap();
        });
        let env = bed.env(&[("CMUX_SOCKET_PATH", socket.to_str().unwrap()), ("CMUX_SURFACE_ID", "me")]);
        let cmux = Cmux::new(&env);
        let sessions = cmux.list().await.unwrap();
        let rows: Vec<_> = sessions.iter().map(|s| (s.session.as_str(), s.name.as_str(), s.dir.as_str())).collect();
        assert_eq!(rows, [("s1", "work", "repo"), ("s2", "work", "repo")]);
        let prompt = |session: &str| Prompt { session: session.into(), text: "do it".into(), ..Prompt::default() };
        assert!(cmux.prompt(&prompt("s2")).await.is_err(), "someone types there");
        let Ok(Answer::Later(answer)) = cmux.prompt(&prompt("s1")).await else { panic!() };
        assert_eq!(answer.await.as_deref(), Some("done"));
        assert_eq!(cmux.create("/a/new", "codex").await.unwrap().session, "s9");
        assert!(cmux.create("/a/new", "bash").await.is_err());
    }
}
