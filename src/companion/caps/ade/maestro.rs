//! Maestro agents run headless, which also works while no tab of them is open.

use super::{Answer, Driver, Fault, begin, target};
use crate::{
    Result,
    companion::caps::{
        fail,
        proc::{Env, Spec, run_json},
        shared::{Prompt, Session, unexpected},
    },
    util,
};
use futures::future::join_all;
use serde_json::Value;

const ID: &str = "maestro";
const PROGRAM: &str = "maestro-cli";

pub struct Maestro {
    env: Env,
}

struct Provider {
    session: Session,
    agent: String,
    /// The provider's conversation to continue; without one a new conversation starts.
    conversation: Option<String>,
}

impl Maestro {
    pub fn new(env: &Env) -> Self {
        Self { env: env.clone() }
    }

    fn spec(&self, args: &[&str], seconds: f64) -> Result<Spec> {
        let program = self.env.which(PROGRAM).ok_or_else(|| fail("Maestro is not installed."))?;
        Ok(Spec::new(program, args).env(self.env.child(&[])).timeout(seconds))
    }

    async fn providers(&self) -> Result<Vec<Provider>> {
        let agents =
            run_json(self.spec(&["list", "agents", "--json"], 2.0)?, "Maestro could not list its agents.").await?;
        let agents = agents.as_array().or(agents["agents"].as_array()).ok_or_else(|| unexpected("Maestro"))?;
        // An id that looks like an option could change the command.
        let agents =
            agents.iter().filter(|a| a["id"].as_str().is_some_and(|id| !id.is_empty() && !id.starts_with('-')));
        Ok(join_all(agents.map(|a| self.of_agent(a))).await.into_iter().flatten().collect())
    }

    async fn of_agent(&self, agent: &Value) -> Vec<Provider> {
        let id = agent["id"].as_str().unwrap_or_default();
        let provider = |conversation: Option<&str>, name: &str| {
            let key = util::sha256_hex(format!("{id}\n{}", conversation.unwrap_or_default()));
            let dir = agent["cwd"].as_str().unwrap_or_default();
            let detail = agent["toolType"].as_str().unwrap_or_default();
            let session = Session::new(ID, &format!("provider-{}", &key[..32]), ID, "idle");
            Provider {
                session: session.name(name).dir(dir).detail(detail),
                agent: id.into(),
                conversation: conversation.map(Into::into),
            }
        };
        let name = agent["name"].as_str().unwrap_or_default();
        let mut out = vec![provider(None, name)];
        if agent["toolType"] != "claude-code" {
            return out;
        }
        // An agent whose history cannot be read can still start a conversation.
        let Ok(spec) = self.spec(&["list", "sessions", "--limit", "10", "--json", "--", id], 2.0) else { return out };
        let sessions = run_json(spec, "").await.unwrap_or_default();
        for row in sessions["sessions"].as_array().into_iter().flatten().take(10) {
            let Some(session) = row["sessionId"].as_str().filter(|s| !s.is_empty() && !s.starts_with('-')) else {
                continue;
            };
            let title = row["sessionName"].as_str().unwrap_or_default();
            out.push(provider(Some(session), &if title.is_empty() { name.into() } else { format!("{name}: {title}") }));
        }
        out
    }
}

#[async_trait::async_trait]
impl Driver for Maestro {
    fn name(&self) -> &str {
        ID
    }

    async fn installed(&self) -> bool {
        self.env.which(PROGRAM).is_some()
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        Ok(self.providers().await?.into_iter().map(|p| p.session).collect())
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let providers = self.providers().await?;
        let sessions: Vec<Session> = providers.iter().map(|p| p.session.clone()).collect();
        target(&sessions, prompt, &[])?;
        let provider = providers.iter().find(|p| p.session.session == prompt.session);
        let provider = provider.ok_or_else(|| unexpected("Maestro"))?;
        let mut args = vec!["send"];
        if let Some(conversation) = &provider.conversation {
            args.extend(["--session", conversation]);
        }
        args.extend(["--", &provider.agent, &prompt.text]);
        let spec = self.spec(&args, 600.0)?.limit(2 << 20);
        begin(async move {
            let reply = run_json(spec, "Maestro could not deliver the message.").await?;
            if reply["success"] == false {
                return Err(fail("Maestro could not deliver the message."));
            }
            Ok(reply["response"].as_str().unwrap_or_default().to_string())
        })
        .await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;

    const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys
a = sys.argv[1:]
if a[:2] == ["list", "agents"]:
    print(json.dumps([{"id": "m1", "name": "api", "toolType": "claude-code", "cwd": "/a/api"}, {"id": "m2", "toolType": "codex"}, {"id": "--x"}]))
elif a[:2] == ["list", "sessions"]:
    print(json.dumps({"success": True, "sessions": [{"sessionId": "c9", "sessionName": "fix"}]}))
else: print(json.dumps({"success": a[-1] != "fail", "response": " ".join(a)}))
"#;

    #[tokio::test]
    async fn providers_and_their_conversations_answer() {
        let bed = Bed::new();
        bed.program(PROGRAM, FAKE);
        let maestro = Maestro::new(&bed.env(&[]));
        let sessions = maestro.list().await.unwrap();
        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["api", "api: fix", ""]);
        let prompt = |text: &str, i: usize| Prompt {
            session: sessions[i].session.clone(),
            text: text.into(),
            ..Prompt::default()
        };
        for (i, want) in [(0, "send -- m1 -do"), (1, "send --session c9 -- m1 -do"), (2, "send -- m2 -do")] {
            let Ok(Answer::Later(answer)) = maestro.prompt(&prompt("-do", i)).await else { panic!() };
            assert_eq!(answer.await.as_deref(), Some(want));
        }
        assert!(maestro.prompt(&prompt("fail", 0)).await.is_err());
    }
}
