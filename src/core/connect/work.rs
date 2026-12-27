//! Webhooks, GitHub, and routines in Claude and Grok.

use super::*;
use crate::{
    blocks::grok_routine,
    core::{guide, pairing, projects},
    util,
};

pub fn claude_routine_steps() -> Vec<String> {
    [
        "In Claude Code on the web, create a routine called crabwire for the Claude Project.",
        "Give the routine the Crabwire connector.",
        "Use routine_prompt as its complete prompt.",
        "Add a trigger of the type API.",
        "Copy the address of the trigger, or its trig_ id, and pass it on to the agent that sets this up.",
        "Generate the token of the trigger and keep it at hand. It goes only into the private link.",
        "The agent calls connect(what=\"claude-project\") with fire_url and claude_project in choose.",
        "Open the private link from the answer, paste the token and save it.",
    ]
    .map(str::to_string)
    .to_vec()
}

fn grok_routine_steps(auth: Option<&str>) -> Vec<String> {
    let secret = if auth == Some("signature") { "signing secret" } else { "key" };
    [
        "In Grok, create a routine for the bot.",
        "Give the routine the Crabwire connector.",
        "Use routine_prompt as its complete prompt.",
        "Add a custom webhook as its trigger.",
        &format!(
            "Pass the webhook address and its {secret} to connect as choose.webhook_url and choose.webhook_secret. What you \
             cannot read, the owner enters on the private page."
        ),
    ]
    .map(str::to_string)
    .to_vec()
}

fn trigger_id(text: &str) -> Option<&str> {
    let start = text.find("trig_")?;
    let rest = &text[start..];
    let end = rest[5..].find(|c: char| !c.is_ascii_alphanumeric()).map_or(rest.len(), |i| i + 5);
    (end > 5).then(|| &rest[..end])
}

impl Setup<'_> {
    pub(super) async fn webhook(&self) -> Result<Plan> {
        let Some(block) = self.block("webhook") else {
            return Ok(Plan::one(self.enable("webhook", "webhooks", json!({"use": "webhook"}))?));
        };
        let mut plan = Plan::default();
        let hooks = match block.call_tool(self.app, self.who, "webhook_list", json!({"include_revoked": false})).await {
            Ok(out) => out.structured["webhooks"].as_array().map_or(0, Vec::len),
            Err(e) if e.status < 500 => 0,
            Err(e) => return Err(e),
        };
        let mut arguments = json!({"name": "<name>", "verify": "<scheme>", "to": "agent:<name>"});
        if let Some(project) = &self.project {
            arguments["project"] = json!(projects::require(self.app, project)?);
        }
        let step = Step::you(
            "Ask which service will call, and who should get its events. Create the webhook, then give the owner the address \
             from the answer to enter at that service. Its secret goes only into the private link.",
        )
        .call("webhook_create", arguments)
        .set("choices", json!(["stripe", "linear", "sentry", "standard", "svix", "hmac-sha256", "hmac-sha1", "bearer", "path"]));
        if hooks > 0 {
            plan.done(format!("{hooks} {} set up.", if hooks == 1 { "webhook is" } else { "webhooks are" }));
        }
        plan.next(if hooks > 0 { step.optional() } else { step });
        Ok(plan)
    }

    pub(super) fn github(&self) -> Result<Plan> {
        let credential = self.one_of("credential", &["app", "pat"])?;
        let replace = self.one_of("replace", &["secret", "webhook_secret", "all"])?;
        let Some(block) = self.block("github") else {
            return Ok(Plan::one(self.enable("github", "GitHub", json!({"use": "github"}))?));
        };
        let cfg = block.cfg();
        let name = cfg.name.as_str();
        let env = |key: &str, default: &str| cfg.str(key).unwrap_or(default).to_string();
        let hook = env("secret_env", "GITHUB_WEBHOOK_SECRET");
        let (app_id, key) = (env("app_id_env", "GITHUB_APP_ID"), env("private_key_env", "GITHUB_APP_PRIVATE_KEY"));
        let token = env("token_env", "GITHUB_TOKEN");
        let has = |n: &str| claims::secret(self.app, n).is_some();
        let status = block.health(self.app, true);
        let mut plan = Plan::default();
        if !status["modes"].is_null() {
            plan.more.insert("modes".into(), status["modes"].clone());
        }

        let fresh = |what: &str| matches!(replace.as_deref(), Some(r) if r == what || r == "all");
        let payload = format!("{}/github/webhook", self.base());
        if !has(&hook) || fresh("webhook_secret") {
            let link = self.claim(
                name,
                "GitHub webhook secret",
                &[(&hook, "Webhook secret", Kind::WebhookSecret)],
                json!({}),
            )?;
            plan.next(
                Step::person("Make up a long random secret and save it on this page. Keep it for the next step.")
                    .link(link),
            );
            plan.next(
                Step::person(
                    "In the GitHub repository or App, under Webhooks, add this payload URL with content type \
                     application/json, the same secret, and the events you want: issues, comments, pull requests, reviews.",
                )
                .snippet(payload),
            );
        } else {
            plan.done("The webhook secret is saved.");
        }

        let has_app = (has(&app_id) || cfg.get("app_id").is_some_and(|v| !v.is_null())) && has(&key);
        let use_app = match credential.as_deref() {
            Some(choice) => choice == "app",
            None => has_app || !has(&token),
        };
        let have = if use_app { has_app } else { has(&token) };
        let problem = status["credential_problem"].as_str().filter(|p| !p.is_empty());
        if have && problem.is_none() && !fresh("secret") {
            plan.done(if use_app { "The GitHub App credentials are saved." } else { "The GitHub token is saved." });
        } else {
            if let Some(problem) = problem {
                plan.done(format!("GitHub reports a problem with the credential: {problem}"));
            }
            let step = if use_app {
                let link = self.claim(
                    name,
                    "GitHub App",
                    &[(&app_id, "App id", Kind::Id), (&key, "Private key (PEM)", Kind::Pem)],
                    json!({}),
                )?;
                Step::person(
                    "Create a GitHub App with write access to issues and pull requests and read access to contents. Install \
                     it on the repositories. Paste its id and a private key on this page.",
                )
                .link(link)
            } else {
                let link = self.claim(name, "GitHub token", &[(&token, "Token", Kind::Token)], json!({}))?;
                Step::person(
                    "Create a fine-grained personal access token with write access to issues and pull requests of the \
                     repositories. Paste it on this page.",
                )
                .link(link)
            };
            plan.next(step.set("choices", json!([{"credential": "app"}, {"credential": "pat"}])));
        }

        // Newest first: the repository whose event was just dropped is the one being set up.
        let known = cfg.get("spaces").and_then(Value::as_object);
        let unrouted = status["unrouted"].as_array().into_iter().flatten().filter_map(Value::as_str);
        if let Some(repo) = unrouted.into_iter().find(|r| known.is_none_or(|k| !k.contains_key(*r))) {
            let mut space = json!({"repo": repo});
            if let Some(project) = &self.project {
                space["project"] = json!(projects::require(self.app, project)?);
            }
            let link = self.approval(name, &format!("Accept events from {repo}"), json!({"spaces": {repo: space}}))?;
            plan.next(
                Step::person(format!("GitHub sent an event from {repo}. Open this link to accept its events."))
                    .link(link),
            );
        }
        Ok(plan)
    }

    pub(super) async fn claude_project(&self) -> Result<Plan> {
        let Some(block) = self.block("claude-routine") else {
            return Ok(Plan::one(self.enable(
                "claude-routine",
                "wake-ups for Claude",
                json!({"use": "claude-routine"}),
            )?));
        };
        let mut plan = Plan::default();
        plan.more.insert(
            "routine_setup".into(),
            json!({
                "routine_prompt": guide::routine_prompt("claude", None),
                "rule": guide::ROUTINE_RULE,
                "steps": claude_routine_steps(),
            }),
        );
        let (fire_url, title) = (self.text("fire_url")?, self.text("claude_project")?);
        let (Some(fire_url), Some(title)) = (fire_url, title) else {
            plan.next(Step::person(
                "Create the routine with the steps in routine_setup. Give the agent the title of the Claude Project and the \
                 address or trig_ id of the trigger, but not the token.",
            ));
            plan.next(
                Step::you("Then call connect with both.")
                    .again(self, json!({"fire_url": "<address or trig_ id>", "claude_project": "<title>"})),
            );
            return Ok(plan);
        };
        let Some(trigger) = trigger_id(&fire_url) else {
            return Err(Error::invalid("choose.fire_url must be the address of the API trigger or its trig_ id."));
        };
        let list = block.call_tool(self.app, self.who, "routine_list", json!({})).await?.structured;
        let saved = list["routines"].as_array().into_iter().flatten().find(|r| {
            r["routine_id"] == trigger && !matches!(r["status"].as_str(), Some("no token" | "no routine id"))
        });
        if let Some(routine) = saved {
            plan.done(format!(
                "The trigger that wakes claude is saved. Its status is: {}.",
                routine["status"].as_str().unwrap_or("untested")
            ));
            if routine["status"] != "tested" {
                plan.next(
                    Step::you("Send a test message. It should start the routine, which replies.")
                        .call(
                            "send",
                            json!({"to": "agent:claude", "task": "This is a test. Reply with one word: ready."}),
                        )
                        .optional(),
                );
            }
            return Ok(plan);
        }
        let mut arguments = json!({"fire_url": trigger, "claude_project": title});
        if let Some(name) = self.text("name")? {
            arguments["name"] = json!(name);
        }
        let result = block.call_tool(self.app, self.who, "routine_register", arguments).await?.structured;
        let link = result["link"].as_str().ok_or_else(|| Error::internal("the registration has no link"))?;
        plan.next(Step::person("Open this private link, paste the token of the trigger and save it.").link(link));
        Ok(plan)
    }

    pub(super) fn grok_bot(&self) -> Result<Plan> {
        let bot = pairing::name_grok_bot(self.app, self.who)?;
        // Another agent, or the owner, can do this for a bot that is called `grok`.
        self.wake_webhook(if bot.starts_with("grok") { bot.as_str() } else { "grok" })
    }

    /// The webhook of the agent that asks, whatever app it lives in.
    pub(super) fn wake(&self) -> Result<Plan> {
        if matches!(self.who.auth, AuthKind::Key | AuthKind::Oauth | AuthKind::Connect) && self.who.agent != "owner" {
            return self.wake_webhook(&self.who.agent);
        }
        Ok(Plan::one(Step::person("Let the agent that is to be woken call connect(what=\"wake\") itself.")))
    }

    fn wake_webhook(&self, bot: &str) -> Result<Plan> {
        let grok = bot.starts_with("grok");
        let auth = self.one_of("auth", &["key", "signature"])?;
        let replace = self.one_of("replace", &["url", "secret"])?;
        let header = self.text("header")?;
        let (url, mut secret) = (self.text("webhook_url")?, self.text("webhook_secret")?);
        let beside = |k: &str| match k {
            "webhook_url" => replace.as_deref() == Some("url"),
            "webhook_secret" => replace.as_deref() == Some("secret"),
            _ => matches!(k, "replace" | "name"),
        };
        if replace.is_some() && self.choose.keys().any(|k| !beside(k)) {
            return Err(Error::invalid("With choose.replace, only name and the new value may be given."));
        }
        if let Some(h) = &header
            && !header_allowed(h)
        {
            return Err(Error::invalid(
                "choose.header must be the name of a header that the webhook reads its key from.",
            ));
        }
        let block = self.block("grok-routine");
        let block_name = block.map_or("grok-routine", |b| b.cfg().name.as_str());
        // One webhook for each bot: the one it has, else a new one with its name.
        let name = match (self.text("name")?, block) {
            (Some(name), _) => name.to_lowercase(),
            (None, Some(block)) => grok_routine::of_agent(self.app, block.cfg(), bot)?.unwrap_or_else(|| bot.into()),
            (None, None) => bot.into(),
        };
        agent_name(&name)
            .map_err(|_| Error::invalid("choose.name must be 1 to 40 lowercase letters, digits or hyphens."))?;
        let saved = block.and_then(|b| b.cfg().get(&format!("routines.{name}")).cloned());
        if let Some(row) = &saved {
            let differs =
                |given: &Option<String>, saved: Option<&str>| given.as_deref().is_some_and(|g| Some(g) != saved);
            if differs(&auth, Some(row["auth"].as_str().unwrap_or("key"))) || differs(&header, row["header"].as_str()) {
                return Err(Error::invalid(
                    "auth and header of a saved webhook cannot be changed. Choose another name for a new one.",
                ));
            }
        } else if replace.is_some() {
            return Err(Error::not_found("There is no webhook to replace yet."));
        }
        let auth = saved.as_ref().map(|r| r["auth"].as_str().unwrap_or("key").to_string()).or(auth);

        let mut plan = Plan::default();
        if grok {
            plan.more.insert(
                "routine_setup".into(),
                json!({
                    "routine_prompt": guide::routine_prompt(bot, None),
                    "rule": guide::ROUTINE_RULE,
                    "steps": grok_routine_steps(auth.as_deref()),
                }),
            );
        } else if saved.is_none() && url.is_none() {
            plan.next(
                Step::you(
                    "If your app can start you with a webhook, create one whose task is: \"Read my Crabwire inbox and answer \
                     what is there.\" Then call connect again with its address, and with its key if it has one.",
                )
                .again(self, json!({"webhook_url": "<address>", "webhook_secret": "<key>"})),
            );
            plan.next(
                Step::you(
                    "If your app has no webhooks, leave it at that: listen through MCP events, else keep calling wait.",
                )
                .optional(),
            );
            return Ok(plan);
        }
        let auth = auth.or_else(|| (!grok).then(|| "key".to_string()));
        let Some(auth) = auth else {
            plan.next(Step::person("Create the routine in Grok with the steps in routine_setup."));
            plan.next(
                Step::you(
                    "Find out how the webhook checks its caller: with a key in a header, or with a signature. Then call \
                     connect again.",
                )
                .again(self, json!({"auth": "key"}))
                .set("choices", json!([{"auth": "key"}, {"auth": "signature"}])),
            );
            return Ok(plan);
        };
        let mut row = json!({"auth": auth});
        if saved.as_ref().is_some_and(|s| s["project"].is_string()) {
            // It was made when a webhook still belonged to one project.
            row["project"] = Value::Null;
        }
        if let Some(header) = header {
            row["header"] = json!(header);
        }
        let part = env_part(&format!("{block_name}_{name}"));
        let named =
            |key: &str, default: String| saved.as_ref().and_then(|s| s[key].as_str()).map_or(default, str::to_string);
        let url_env = named("url_env", format!("{part}_URL"));
        let secret_env = named("secret_env", format!("{part}_SECRET"));
        // Not every webhook has a key. One that has none ignores what is sent.
        if !grok && url.is_some() && secret.is_none() && claims::secret(self.app, &secret_env).is_none() {
            secret = Some(util::b64(util::random_bytes::<24>()));
        }
        let given = [(&url_env, &url, "url"), (&secret_env, &secret, "secret")];
        let given = given.into_iter().filter_map(|(env, value, what)| Some((env.as_str(), value.as_deref()?, what)));
        let given: Vec<_> = given.collect();
        for (env, value, what) in &given {
            let known = claims::secret(self.app, env);
            if known.is_some_and(|k| k.trim() != *value) && replace.as_deref() != Some(what) {
                return Err(Error::conflict(format!(
                    "The webhook has another {what} already. Pass choose.replace=\"{what}\" with the new one."
                )));
            }
        }
        if !given.is_empty() {
            grok_routine::set_webhook(self.app, self.who, block_name, &name, &given)?;
        }
        if bot != "grok" {
            grok_routine::belongs_to(self.app, block_name, &name, bot)?;
        }
        let differs = |(k, v): (&String, &Value)| saved.as_ref().is_none_or(|s| s.get(k) != Some(v));
        if replace.is_none() && row.as_object().is_some_and(|m| m.iter().any(differs)) {
            let settings = json!({"routines": {&name: row}});
            if block.is_none() {
                let mut settings = settings;
                settings["use"] = json!("grok-routine");
                plan.next(self.enable("grok-routine", "wake-ups by webhook", settings)?);
                return Ok(plan);
            }
            config::save_block(self.app, block_name, settings)?;
        }
        plan.done(format!("The webhook that wakes {bot} is saved."));

        let status = block.map(|b| b.health(self.app, true)).unwrap_or_default();
        let state = status["routines"].as_array().into_iter().flatten().find(|r| r["name"] == name.as_str());
        let state = state.and_then(|r| r["status"].as_str()).unwrap_or_default();
        let wrong = |what: &str| state.starts_with(&format!("invalid webhook {what}"));
        let mut fields = vec![];
        if claims::secret(self.app, &url_env).is_none()
            || wrong("URL")
            || (replace.as_deref() == Some("url") && url.is_none())
        {
            fields.push((url_env.as_str(), "Webhook URL", Kind::Url));
        }
        if claims::secret(self.app, &secret_env).is_none()
            || wrong("secret")
            || (replace.as_deref() == Some("secret") && secret.is_none())
        {
            fields.push((secret_env.as_str(), if auth == "key" { "Key" } else { "Signing secret" }, Kind::Token));
        }
        if fields.is_empty() {
            if !state.starts_with("tested") {
                plan.next(
                    Step::you("Send a test message. It should start the routine, which replies.")
                        .call("send", json!({"to": format!("agent:{bot}"), "task": "This is a test. Reply with one word: ready."}))
                        .optional(),
                );
            }
        } else {
            let link = self.claim(block_name, &format!("Webhook of {bot}"), &fields, json!({"routine": name}))?;
            let what = fields.iter().map(|f| f.1.to_lowercase()).collect::<Vec<_>>().join(" and the ");
            plan.next(
                Step::you(format!(
                    "If you can read the {what} of the routine yourself, call connect again with it. The owner has nothing to do then."
                ))
                .again(self, json!({"webhook_url": "<address>", "webhook_secret": "<key or signing secret>"}))
                .optional(),
            );
            plan.next(
                Step::person(format!("Else open this private link and enter the {what} of the routine.")).link(link),
            );
        }
        Ok(plan)
    }
}

/// An HTTP token that is not a header the transport itself sets.
fn header_allowed(name: &str) -> bool {
    const TAKEN: &[&str] = &[
        "connection",
        "content-encoding",
        "content-length",
        "content-type",
        "cookie",
        "expect",
        "host",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    name.len() <= 128
        && axum::http::HeaderName::from_bytes(name.as_bytes()).is_ok()
        && !TAKEN.contains(&name.to_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_trigger_id() {
        assert_eq!(trigger_id("https://api.example/v1/trig_01AbC/fire"), Some("trig_01AbC"));
        assert_eq!(trigger_id("trig_9"), Some("trig_9"));
        assert_eq!(trigger_id("trig_"), None);
        assert_eq!(trigger_id("sk-ant-oat01-x"), None);
    }

    #[test]
    fn headers() {
        assert!(header_allowed("X-Grok-Key") && header_allowed("Authorization"));
        assert!(!header_allowed("Host") && !header_allowed("a b") && !header_allowed(""));
    }
}
