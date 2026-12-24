//! Apps that sign in, coding agents, and tools that hold a paired key.

use super::*;

/// How one coding client is set up. `{url}` is the MCP address; keys appear as `<key>`.
struct Client {
    name: &'static str,
    title: &'static str,
    /// Where the snippet goes: a file, or the terminal.
    place: &'static str,
    /// Configuration when the client signs in by itself.
    oauth: Option<&'static str>,
    /// How the sign-in is started.
    sign_in: &'static str,
    /// Configuration with a key.
    bearer: &'static str,
}

const TERMINAL: &str = "a terminal";

const CLIENTS: &[Client] = &[
    Client {
        name: "claude-code",
        title: "Claude Code",
        place: TERMINAL,
        oauth: Some("claude mcp add --transport http --scope user swb {url}"),
        sign_in: "Start claude, run /mcp, choose swb and sign in.",
        bearer: "claude mcp add --transport http --scope user swb {url} --header \"Authorization: Bearer <key>\"",
    },
    Client {
        name: "codex",
        title: "Codex",
        place: "~/.codex/config.toml",
        oauth: Some("[mcp_servers.swb]\nurl = \"{url}\""),
        sign_in: "Run codex mcp login swb and sign in.",
        bearer: "[mcp_servers.swb]\nurl = \"{url}\"\nbearer_token_env_var = \"SWB_KEY\"",
    },
    Client {
        name: "antigravity-cli",
        title: "Antigravity CLI",
        place: "~/.gemini/config/mcp_config.json",
        oauth: Some("{\"mcpServers\": {\"swb\": {\"serverUrl\": \"{url}\"}}}"),
        sign_in: "Start agy, run /mcp, choose swb and sign in.",
        bearer: "{\"mcpServers\": {\"swb\": {\"serverUrl\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "goose",
        title: "Goose",
        place: "~/.config/goose/config.yaml",
        oauth: Some(
            "extensions:\n  swb:\n    enabled: true\n    type: streamable_http\n    name: swb\n    uri: {url}\n    timeout: 300",
        ),
        sign_in: "Start goose. It opens the browser for the sign-in at the first connection.",
        bearer: "extensions:\n  swb:\n    enabled: true\n    type: streamable_http\n    name: swb\n    uri: {url}\n    timeout: 300\n    headers:\n      Authorization: Bearer <key>",
    },
    Client {
        name: "opencode",
        title: "OpenCode",
        place: "~/.config/opencode/opencode.json",
        oauth: Some("{\"mcp\": {\"swb\": {\"type\": \"remote\", \"url\": \"{url}\", \"enabled\": true}}}"),
        sign_in: "Run opencode mcp auth swb and sign in.",
        bearer: "{\"mcp\": {\"swb\": {\"type\": \"remote\", \"url\": \"{url}\", \"enabled\": true, \"oauth\": false, \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "cline",
        title: "Cline",
        place: "~/.cline/data/settings/cline_mcp_settings.json",
        oauth: Some("{\"mcpServers\": {\"swb\": {\"type\": \"streamableHttp\", \"url\": \"{url}\"}}}"),
        sign_in: "Run cline mcp, choose swb and sign in.",
        bearer: "{\"mcpServers\": {\"swb\": {\"type\": \"streamableHttp\", \"url\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "kiro",
        title: "Kiro",
        place: "~/.kiro/settings/mcp.json",
        oauth: Some("{\"mcpServers\": {\"swb\": {\"url\": \"{url}\"}}}"),
        sign_in: "Start Kiro and sign in when it asks for the swb server.",
        bearer: "{\"mcpServers\": {\"swb\": {\"url\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "qwen-code",
        title: "Qwen Code",
        place: "~/.qwen/settings.json",
        oauth: Some("{\"mcpServers\": {\"swb\": {\"httpUrl\": \"{url}\"}}}"),
        sign_in: "Start qwen, run /mcp auth swb and sign in.",
        bearer: "{\"mcpServers\": {\"swb\": {\"httpUrl\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "amp",
        title: "Amp",
        place: "~/.config/amp/settings.json",
        oauth: None,
        sign_in: "",
        bearer: "{\"amp.mcpServers\": {\"swb\": {\"url\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}",
    },
    Client {
        name: "droid",
        title: "Droid",
        place: TERMINAL,
        oauth: Some("droid mcp add swb {url} --type http"),
        sign_in: "Start droid, run /mcp, choose swb and sign in.",
        bearer: "droid mcp add swb {url} --type http --no-oauth --header \"Authorization: Bearer <key>\"",
    },
    Client {
        name: "other",
        title: "another coding agent",
        place: "its MCP configuration",
        oauth: None,
        sign_in: "",
        bearer: GENERIC,
    },
];

const GENERIC: &str = "{\"mcpServers\": {\"swb\": {\"type\": \"http\", \"url\": \"{url}\", \"headers\": {\"Authorization\": \"Bearer <key>\"}}}}";
const OPENCLAW: &str = "openclaw mcp set swb '{\"transport\":\"streamable-http\",\"url\":\"{url}\",\"headers\":{\"Authorization\":\"Bearer ${SWB_KEY}\"}}'";

pub fn is_coding_agent(name: &str) -> bool {
    CLIENTS.iter().any(|c| c.name == name && name != "other")
}

fn client_names() -> Vec<&'static str> {
    CLIENTS.iter().map(|c| c.name).collect()
}

impl Setup<'_> {
    /// Hosted apps reach the server over the internet; programs on this computer also through localhost.
    fn oauth_ready(&self, local: bool) -> bool {
        let Some(url) = self.base.as_deref().and_then(|b| url::Url::parse(b).ok()) else { return false };
        match url.scheme() {
            "https" => !matches!(url.host_str(), None | Some("localhost" | "127.0.0.1" | "[::1]")),
            "http" => local && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            _ => false,
        }
    }

    fn oauth_line(&self) -> &'static str {
        if self.oauth_ready(true) { "OAuth sign-in: available." } else { "OAuth sign-in: needs an HTTPS public URL." }
    }

    pub(super) fn app_sign_in(&self) -> Result<Plan> {
        let (title, path) = match self.what.as_str() {
            "chatgpt" => (
                "ChatGPT",
                "In ChatGPT on the web, open Settings, then Apps and connectors. Turn on developer mode under advanced \
                 settings, choose Create, and paste this address as the MCP server URL with OAuth",
            ),
            "claude" => (
                "Claude",
                "In Claude, open Settings, then Connectors, and choose Add custom connector. Name it SwB and paste this \
                 address",
            ),
            "grok" => {
                ("Grok", "In Grok, open Settings, then Connectors, add a custom connector and paste this address")
            }
            _ => (
                "Muse",
                "In the Meta AI app, open Settings, then Connections, add an MCP server and paste this address",
            ),
        };
        if !self.oauth_ready(false) {
            return Ok(Plan::one(Step::person(format!(
                "{title} can only reach a public HTTPS address. Put the server behind one, for example with a tunnel \
                 or a reverse proxy, set public_url in the configuration to it, restart, and call connect again."
            ))));
        }
        if self.signed_in(&self.what)? {
            return Ok(Plan { done: vec![format!("{title} is signed in as {}.", self.what)], ..Plan::default() });
        }
        let mut plan = Plan::default();
        plan.done(format!("MCP URL: {}.", self.mcp_url()));
        plan.next(
            Step::person(format!("{path}. Sign in as the owner and approve the access.")).snippet(self.mcp_url()),
        );
        plan.next(
            Step::person(format!(
                "Start a new chat in {title}, turn SwB on in it, and ask: \"Call setup_test, then inbox.\""
            ))
            .optional(),
        );
        Ok(plan)
    }

    pub(super) async fn mcp_client(&self) -> Result<Plan> {
        let mut plan = Plan::default();
        plan.done(format!("MCP URL: {}.", self.mcp_url()));
        plan.done(self.oauth_line());
        let Some(agent) = self.text("agent")? else {
            plan.next(
                Step::you("Choose a short name for the agent that will use this client. It becomes its mailbox name.")
                    .again(self, json!({"agent": "<agent name>"})),
            );
            return Ok(plan);
        };
        let agent = agent_name(&agent)?;
        if self.has_key(&agent).await? {
            plan.done(format!("{agent} has a key."));
            plan.next(self.use_key("the MCP configuration of the client", GENERIC).optional());
            return Ok(plan);
        }
        self.pair(&mut plan, &agent, "mcp-client");
        plan.next(self.use_key("the MCP configuration of the client", GENERIC));
        Ok(plan)
    }

    /// True when a paired key fits `agent` and the project in question.
    pub(super) async fn has_key(&self, agent: &str) -> Result<bool> {
        let Some(project) = &self.project else {
            return Ok(pairing::agents(self.app)?.iter().any(|a| a == agent));
        };
        let list =
            pairing::call(self.app, self.who, "connect_list", json!({"include_revoked": false})).await?.structured;
        let keys = list["keys"].as_array().into_iter().flatten();
        Ok(keys
            .into_iter()
            .any(|k| k["agent"] == agent && k["project"] == project.as_str() && k["revoked_at"].is_null()))
    }

    /// A one-time code, and its exchange for a key on the computer that keeps it.
    fn pair(&self, plan: &mut Plan, agent: &str, client: &str) {
        let mut arguments = json!({"agent": agent, "client": client});
        if let Some(project) = &self.project {
            arguments["project"] = json!(project);
        }
        plan.next(Step::you("Create a pairing code. It works once, for ten minutes.").call("connect_code", arguments));
        plan.next(
            Step::person(
                "On the computer that runs the client, exchange the code for the key. The key is shown once: keep it \
                 there and do not send it to anybody, agents included.",
            )
            .snippet(format!(
                "curl -sS -X POST {}/connect -H 'Content-Type: application/json' -d '{{\"code\":\"<code>\"}}'",
                self.base()
            )),
        );
    }

    fn use_key(&self, place: &str, snippet: &str) -> Step {
        let put = if place == TERMINAL { "Run this in a terminal".into() } else { format!("Add this to {place}") };
        let key = if snippet.contains("SWB_KEY") {
            "Set the environment variable SWB_KEY to the key."
        } else {
            "Replace <key> with the key."
        };
        Step::person(format!("{put}, then restart the client. {key}"))
            .snippet(snippet.replace("{url}", &self.mcp_url()))
    }

    pub(super) async fn coding_agent(&self) -> Result<Plan> {
        let mut names = client_names();
        names.push("gemini-cli");
        let Some(agent) = self.one_of("agent", &names)? else {
            let mut plan = Plan::default();
            plan.done(format!("MCP URL: {}.", self.mcp_url()));
            plan.next(
                Step::you("Choose the coding agent.")
                    .again(self, json!({"agent": "<name>"}))
                    .set("choices", client_names()),
            );
            return Ok(plan);
        };
        let agent = if agent == "gemini-cli" { "antigravity-cli".to_string() } else { agent };
        let Some(client) = CLIENTS.iter().find(|c| c.name == agent) else {
            return Err(Error::invalid("Unknown agent."));
        };
        let mut plan = Plan::default();
        plan.done(format!("MCP URL: {}.", self.mcp_url()));
        plan.done(self.oauth_line());
        let signs_in = client.oauth.filter(|_| self.oauth_ready(true));
        // `other` has no name of its own, so nobody can tell whether it is connected. A key from the configuration says
        // nothing about this client either: anything may be using it.
        let signed_in = self.project.is_none() && self.signed_in(&agent)?;
        let connected = agent != "other" && (signed_in || self.has_key(&agent).await?);
        let title = client.title;
        if connected {
            plan.done(format!("{title} is connected as {agent}."));
        } else if let Some(snippet) = signs_in {
            let text = match client.place {
                TERMINAL => "Run this in a terminal.".to_string(),
                file => format!("Add this to {file}."),
            };
            plan.next(Step::person(text).snippet(snippet.replace("{url}", &self.mcp_url())));
            plan.next(Step::person(client.sign_in));
        } else {
            let name = if agent == "other" { "<agent name>" } else { agent.as_str() };
            self.pair(&mut plan, name, client.name);
            plan.next(self.use_key(client.place, client.bearer));
        }
        let wait = Step::person(format!(
            "In {title}, ask: \"Call swb_guide, then inbox. Look into inbox again whenever you finish a task.\" A terminal \
             agent sees new messages only when it calls inbox or wait."
        ));
        plan.next(if connected { wait.optional() } else { wait });
        self.companion_steps(&mut plan, &agent)?;
        Ok(plan)
    }

    /// Programs that keep a key of their own.
    pub(super) async fn agent_tool(&self) -> Result<Plan> {
        self.one_of("delivery", &["mailbox", "cloud"])?;
        let agent = match (self.text("agent")?, self.what.as_str()) {
            (Some(agent), _) => agent_name(&agent)?,
            (None, "agent-tool") => {
                return Ok(Plan::one(
                    Step::you("Choose a short name for the tool. It becomes its mailbox name.")
                        .again(self, json!({"agent": "<agent name>"})),
                ));
            }
            (None, what) => what.to_string(),
        };
        let (place, snippet) = match self.what.as_str() {
            "openclaw" => (TERMINAL, OPENCLAW),
            "amp" => {
                ("~/.config/amp/settings.json", CLIENTS.iter().find(|c| c.name == "amp").map_or(GENERIC, |c| c.bearer))
            }
            _ => ("the MCP configuration of the tool", GENERIC),
        };
        let mut plan = Plan::default();
        plan.done(format!("MCP URL: {}.", self.mcp_url()));
        if self.has_key(&agent).await? {
            plan.done(format!("{agent} has a key."));
            plan.next(self.use_key(place, snippet).optional());
        } else {
            self.pair(&mut plan, &agent, &self.what);
            plan.next(self.use_key(place, snippet));
        }
        if self.what == "conductor" {
            self.conductor_cloud(&mut plan)?;
        }
        self.companion_steps(&mut plan, &agent)?;
        Ok(plan)
    }
}
