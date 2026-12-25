//! One wake of a registered session: which requests each service takes, and what they say about the outcome.

use super::{
    base, bb,
    http::{self, Fail, SMALL, call, failed, id_of, unavailable, unclear},
    keys::{self, Key},
    prompt,
    register::{self, Registration, Service::*, is_test_server},
    sessions,
};
use crate::{
    app::SharedApp,
    companion_server::{prompts, sessions as devices},
    config::BlockCfg,
    core::wakes::{Fired, Wake},
    net,
    types::*,
    util,
};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use std::time::Duration;
use url::{Host, Url};

pub(super) const TIMEOUT: Duration = Duration::from_secs(15);
const PARADEV_TIMEOUT: Duration = Duration::from_secs(60);
const SANDBOX: &str = ".sandbox.supersetusercontent.com";
const GITHUB_VERSION: &str = "2022-11-28";

/// Everything one attempt needs.
pub(super) struct Job<'a> {
    pub app: &'a SharedApp,
    pub cfg: &'a BlockCfg,
    pub registration: &'a Registration,
    pub key: Key,
    pub text: String,
    /// Same for every attempt with one message.
    idempotency: String,
}

pub(super) async fn fire(app: &SharedApp, cfg: &BlockCfg, r: &Registration, wake: &Wake) -> Fired {
    let Some(key) = keys::load(app, &r.env()) else { return unavailable() };
    let idempotency = match wake.is_digest() {
        true => util::token(16),
        false => wake.handle.clone(),
    };
    let job = Job { app, cfg, registration: r, key, text: prompt(wake), idempotency };
    let fired = job.run().await;
    if matches!(&fired, Fired::Failed { reason, .. } if reason == "connect_failed")
        && matches!(r.service, Paradev | Bb)
        && wake.trust == Trust::Owner
        && !wake.is_digest()
        && let Some(local) = on_device(app, r, wake).await
    {
        return local;
    }
    fired
}

/// Prompts a session of the same app on one of the owner's computers.
async fn on_device(app: &SharedApp, r: &Registration, wake: &Wake) -> Option<Fired> {
    let all = devices::all(app).ok()?;
    let session = all.iter().find(|s| s.harness == r.service.id() && s.online(app))?;
    let prompt = prompts::Wake {
        handle: wake.handle.clone(),
        session: session.id(),
        agent: Some(r.agent.clone()),
        text: wake.text.clone(),
    };
    let done = prompts::wake(app, &prompt).await.ok()?;
    done.woke.then(|| Fired::Ok(json!({"local_session": session.id()})))
}

impl Job<'_> {
    pub fn idempotency(&self) -> &str {
        &self.idempotency
    }

    /// A JSON post with the usual headers. `to` is an address below the service's base, or a full one.
    pub fn post(&self, to: &str, body: Value) -> RequestBuilder {
        // The public client also checks the address that is dialled.
        let client = if self.registration.url.is_some() { &self.app.net.public } else { &self.app.net.api };
        client.post(to).timeout(TIMEOUT).header("Idempotency-Key", &self.idempotency).json(&body)
    }

    /// Sends a request that carries the saved credential.
    pub async fn call(&self, request: RequestBuilder) -> Result<Value, Fail> {
        let done = call(request, &self.key.value, SMALL).await;
        let (app, cfg, r) = (self.app, self.cfg, self.registration);
        match r.service {
            Bb => self.key.note_with(app, cfg, r.service.title(), &done, || register::pairing_link(app, cfg, r)),
            _ => self.key.note(app, cfg, r.service.title(), &done),
        }
        done
    }

    async fn bearer(&self, to: String, body: Value) -> Result<Value, Fail> {
        self.call(self.post(&to, body).bearer_auth(&self.key.value)).await
    }

    fn base(&self) -> &str {
        let r = self.registration;
        r.url.as_deref().unwrap_or_else(|| base(self.cfg, &format!("api_url.{}", r.service.id()), r.service.base()))
    }

    /// Saves a new session for the next wake.
    pub fn keep(&self, session: &str) {
        if let Err(e) = sessions::started(self.app, self.cfg, self.registration, session) {
            tracing::error!("new cloud session not saved: {e}");
        }
    }

    async fn run(&self) -> Fired {
        let r = self.registration;
        let (base, text) = (self.base(), &self.text);
        let session = r.session.as_deref().unwrap_or_default();
        let account = r.account.as_deref().unwrap_or_default();
        let done = match r.service {
            Factory => return self.factory().await,
            Paradev => return self.paradev().await,
            Bb => return bb::wake(self).await,
            Devin => {
                let to = format!("{base}/v3/organizations/{account}/sessions/{session}/messages");
                self.bearer(to, json!({"message": text})).await
            }
            Tembo => self.bearer(format!("{base}/v1/messages"), json!({"sessionId": session, "content": text})).await,
            Hoplite => self.bearer(format!("{base}/api/threads/{session}/messages"), json!({"content": text})).await,
            Multica => {
                let mention = r.mention.as_deref().unwrap_or_default();
                let body = json!({"content": format!("[@agent](mention://agent/{mention}) {text}"), "steer": true});
                let request = self.post(&format!("{base}/api/issues/{session}/comments"), body);
                self.call(request.bearer_auth(&self.key.value).header("X-Workspace-ID", account)).await
            }
            Boxes => {
                let body = json!({"prompt": text, "target": {"kind": "existing_thread", "threadId": session}});
                self.bearer(base.into(), body).await
            }
            GithubCopilot => {
                let body = json!({"prompt": text, "create_pull_request": false});
                let request = self.post(&format!("{base}/agents/repos/{account}/tasks"), body);
                let request = request.bearer_auth(&self.key.value).header("X-GitHub-Api-Version", GITHUB_VERSION);
                return match self.call(request).await {
                    // Every message gets a task of its own.
                    Ok(task) => fired(task_id(&task["id"]).as_deref()),
                    Err(e) => e.fired(true),
                };
            }
        };
        done.map_or_else(|e| e.fired(true), |_| fired(r.session.as_deref()))
    }

    // ---- Factory ----

    async fn factory(&self) -> Fired {
        let r = self.registration;
        let base = self.base();
        if let Some(environment) = &r.account {
            let target = match &r.session {
                Some(session) => json!({"kind": "session", "sessionId": session}),
                None => json!({"kind": "environment", "environmentId": environment}),
            };
            let body = json!({"prompt": self.text, "target": target});
            return match self.bearer(format!("{base}/droid/execute"), body).await {
                Ok(answer) => {
                    let session = id_of(&answer["sessionId"]);
                    if let Some(session) = session.as_deref().filter(|_| r.session.is_none()) {
                        self.keep(session);
                    }
                    accepted(&answer, session.or(r.session.clone()).as_deref())
                }
                Err(e) => e.fired(false),
            };
        }
        let session = match (&r.session, &r.mention) {
            (Some(session), _) => session.clone(),
            (None, computer) => {
                let body = json!({"computerId": computer});
                let created = match self.bearer(format!("{base}/sessions"), body).await {
                    Ok(answer) => id_of(&answer["sessionId"]),
                    Err(e) => return e.fired(false),
                };
                let Some(session) = created else { return unclear("provider_error") };
                // Saved first: whatever happens to the message, no second session is made.
                self.keep(&session);
                session
            }
        };
        match self.bearer(format!("{base}/sessions/{session}/messages"), json!({"text": self.text})).await {
            Ok(answer) => accepted(&answer, Some(&session)),
            Err(e) => e.fired(false),
        }
    }

    // ---- Paradev ----

    async fn paradev(&self) -> Fired {
        let r = self.registration;
        let workspace = r.workspace.as_deref().unwrap_or_default();
        let (sandbox, token) = match self.sandbox(workspace).await {
            Ok(found) => found,
            Err(fired) => return fired,
        };
        let (procedure, input) = match &r.session {
            Some(terminal) => (
                "terminal.send",
                json!({"workspaceId": workspace, "terminalId": terminal, "text": self.text, "submit": true}),
            ),
            None => {
                ("agents.run", json!({"workspaceId": workspace, "agent": r.provider.as_deref(), "prompt": self.text}))
            }
        };
        let client = &self.app.net.public;
        let request = client.post(format!("{sandbox}/trpc/{procedure}")).timeout(PARADEV_TIMEOUT);
        let request = request.bearer_auth(&token).header("Idempotency-Key", &self.idempotency);
        let answer = match call(request.json(&json!({"json": input})), &token, SMALL).await {
            Ok(mut answer) => answer["result"]["data"]["json"].take(),
            // The token is made for this one call, so a refusal says nothing about the saved key.
            Err(e) if e.is_rejection() => return failed("http_refused"),
            Err(e) => return e.fired(false),
        };
        match &r.session {
            Some(terminal) if answer["submitted"] == true && answer["terminalId"] == terminal.as_str() => {
                fired(Some(terminal))
            }
            Some(_) => unclear("provider_error"),
            None => match id_of(&answer["sessionId"]).filter(|_| answer["kind"] == "terminal") {
                Some(session) => {
                    self.keep(&session);
                    fired(Some(&session))
                }
                None => unclear("provider_error"),
            },
        }
    }

    /// Wakes the workspace. Nothing has been asked of an agent yet, so no failure here is ambiguous.
    async fn sandbox(&self, workspace: &str) -> Result<(String, String), Fired> {
        let to = format!("{}/api/trpc/cloudWorkspace.access", self.base());
        let request = self.app.net.api.post(to).timeout(PARADEV_TIMEOUT);
        let key = &self.key.value;
        let request = match key.starts_with("sk_live_") || key.starts_with("sk_test_") {
            true => request.header("x-api-key", key),
            false => request.bearer_auth(key),
        };
        let request = request
            .header("x-superset-organization-id", self.registration.account.as_deref().unwrap_or_default())
            .json(&json!({"json": {"id": workspace, "wake": true}}));
        let mut answer = self.call(request).await.map_err(|e| e.before_work())?;
        let access = answer["result"]["data"]["json"].take();
        let url = access["url"].as_str().unwrap_or_default();
        let token = access["token"].as_str().filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()));
        match (is_sandbox(url), token) {
            (true, Some(token)) => Ok((url.trim_end_matches('/').to_string(), token.to_string())),
            _ => Err(failed("provider_error")),
        }
    }
}

/// HTTPS on the usual port, exactly one label below the provider's sandbox domain, and nothing hidden in the address.
fn is_sandbox(url: &str) -> bool {
    if is_test_server(url) {
        return true;
    }
    let Ok(parsed) = Url::parse(url) else { return false };
    let label = match parsed.host() {
        Some(Host::Domain(host)) => host.strip_suffix(SANDBOX),
        _ => None,
    };
    net::check_public_url(url).is_ok()
        && !url.contains('@')
        && parsed.query().is_none()
        && label.is_some_and(|l| !l.is_empty() && !l.contains('.'))
}

fn fired(session: Option<&str>) -> Fired {
    Fired::Ok(session.map_or_else(|| json!({}), |s| json!({"session": s})))
}

/// Factory names the message it took; without that, nobody knows whether it did.
fn accepted(answer: &Value, session: Option<&str>) -> Fired {
    let named = |v: &Value| v.as_str().is_some_and(|id| !id.is_empty());
    match named(&answer["messageId"]) || named(&answer["message"]["id"]) {
        true => fired(session),
        false => unclear("provider_error"),
    }
}

/// GitHub's ids may be numbers.
fn task_id(id: &Value) -> Option<String> {
    id.as_u64().map(|n| n.to_string()).or_else(|| http::id_of(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_sandboxes_get_a_token() {
        for good in ["https://ab-12.sandbox.supersetusercontent.com", "https://x.sandbox.supersetusercontent.com:443/a"]
        {
            assert!(is_sandbox(good), "{good}");
        }
        for bad in [
            "",
            "http://x.sandbox.supersetusercontent.com",
            "https://sandbox.supersetusercontent.com",
            "https://a.b.sandbox.supersetusercontent.com",
            "https://x.sandbox.supersetusercontent.com.evil.example",
            "https://xsandbox.supersetusercontent.com",
            "https://x.sandbox.supersetusercontent.com:8443",
            "https://u:p@x.sandbox.supersetusercontent.com",
            "https://@x.sandbox.supersetusercontent.com",
            "https://x.sandbox.supersetusercontent.com/?a=b",
            "https://x.sandbox.supersetusercontent.com/#a",
            "https://evil.example/x.sandbox.supersetusercontent.com",
        ] {
            assert!(!is_sandbox(bad), "{bad}");
        }
    }
}
