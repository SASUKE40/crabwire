//! Chat services: turn the block on, take the token, place the bot, name the owner.

use super::*;

/// What a chat service needs before its bot can start.
struct Service {
    title: &'static str,
    /// Settings that `choose` may carry into the approval.
    token: Option<(&'static str, &'static str)>,
    how: &'static str,
}

fn service(kind: &str) -> Service {
    match kind {
        "discord" => Service {
            title: "Discord",
            token: Some(("DISCORD_BOT_TOKEN", "Bot token")),
            how: "At https://discord.com/developers/applications create an application. Under Bot, turn on Message Content \
                  Intent and reset the token. Paste the token on this page.",
        },
        "telegram" => Service {
            title: "Telegram",
            token: Some(("TELEGRAM_BOT_TOKEN", "Bot token")),
            how: "In Telegram, open https://t.me/BotFather, send /newbot and answer its questions. Paste the token on this page.",
        },
        "matrix" => Service {
            title: "Matrix",
            token: Some(("MATRIX_BOT_TOKEN", "Access token")),
            how: "Create an account for the bot on your homeserver and get an access token for it. Paste the token on this page.",
        },
        "slack" => Service { title: "Slack", token: None, how: "" },
        "lark" => Service { title: "Lark", token: None, how: "" },
        "wechat" => Service { title: "WeChat", token: None, how: "" },
        _ => Service { title: "iMessage", token: None, how: "" },
    }
}

/// Status of a chat block for the owner: `<block>_status`, else its health.
async fn status(setup: &Setup<'_>, block: &Arc<dyn Block>) -> Value {
    let tool = format!("{}_status", block.cfg().name);
    match block.call_tool(setup.app, setup.who, &tool, json!({})).await {
        Ok(out) if out.structured.is_object() => out.structured,
        _ => block.health(setup.app, true),
    }
}

fn texts(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

/// An id that a provider gives as text or number.
fn id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl Setup<'_> {
    pub(super) async fn chat(&self) -> Result<Plan> {
        let kind = self.what.as_str();
        let service = service(kind);
        let mut settings = self.chat_settings()?;
        let Some(block) = self.block(kind) else {
            if kind == "matrix" && settings.get("homeserver").is_none() {
                return Ok(Plan::one(
                    Step::you("Ask for the address of the Matrix homeserver.")
                        .again(self, json!({"homeserver": "https://matrix.example.org"})),
                ));
            }
            settings["use"] = json!(kind);
            return Ok(Plan::one(self.enable(kind, service.title, settings)?));
        };
        let name = block.cfg().name.clone();
        let mut plan = Plan::default();
        plan.done(format!("{} is turned on.", service.title));

        // A choice that differs from what is saved needs the owner's word like the first one did.
        let differs = |(k, v): (&String, &Value)| block.cfg().get(k) != Some(v);
        if settings.as_object().is_some_and(|m| m.iter().any(differs)) {
            let link = self.approval(&name, &format!("Change the settings of {}", service.title), settings)?;
            plan.next(Step::person("Open this link and approve the new settings. Then call connect again.").link(link));
            return Ok(plan);
        }

        let status = status(self, block).await;
        if !status["modes"].is_null() {
            plan.more.insert("modes".into(), status["modes"].clone());
        }
        let missing = texts(&status["missing"]);
        match kind {
            "imessage" => self.imessage(&mut plan, block, &status)?,
            "slack" => {
                if !self.slack_ready(&mut plan, block, &status)? {
                    return Ok(plan);
                }
            }
            "lark" if status["setup"]["credentials_saved"] == false => {
                plan.next(
                    Step::person(
                        "At https://open.larksuite.com (or https://open.feishu.cn) create a custom app with a bot. Save its \
                         app id, app secret, verification token and encrypt key on this page.",
                    )
                    .link(format!("{}/connections/lark", self.base())),
                );
                return Ok(plan);
            }
            "wechat" if status["connected"] != true && status["setup"]["login"]["state"] != "confirmed" => {
                let more = if self.flag("existing_binding")? == Some(true) {
                    " Use the same WeChat account as before; another one is refused."
                } else {
                    ""
                };
                let text = format!("Open this page and scan the QR code with WeChat.{more}");
                plan.next(Step::person(text).link(format!("{}/connections/wechat", self.base())));
                return Ok(plan);
            }
            _ => {}
        }
        if let Some((env, label)) = service.token {
            let standard = if kind == "matrix" { format!("{}_BOT_TOKEN", env_part(&name)) } else { env.to_string() };
            let env = block.cfg().str("token_env").unwrap_or(&standard);
            let refused = missing.iter().any(|m| m.starts_with("Replace the ") && m.contains(env));
            if refused || claims::secret(self.app, env).is_none() {
                let title = format!("{} for {}", label, service.title);
                let link = self.claim(&name, &title, &[(env, label, Kind::Token)], json!({}))?;
                let text = if refused {
                    format!("{} refused the token. Create a new one and paste it on this page.", service.title)
                } else {
                    service.how.to_string()
                };
                plan.next(Step::person(text).link(link));
                return Ok(plan);
            }
            plan.done(format!("The {} token is saved.", service.title));
        }

        self.place(&mut plan, block, &status)?;
        self.name_owner(&mut plan, block, &status)?;
        if kind == "lark"
            && status["setup"]["request_verified"] == false
            && let Some(url) = status["setup"]["request_url"].as_str()
        {
            plan.next(
                Step::person(
                    "In the developer console of the app, under Events, set this as the request URL and save.",
                )
                .snippet(url),
            );
        }
        for text in missing {
            // iMessage names the same steps itself.
            if kind != "imessage" {
                plan.next(Step::person(text));
            }
        }
        self.finishing_touches(&mut plan, block, &status);
        Ok(plan)
    }

    /// Settings from `choose`, checked.
    fn chat_settings(&self) -> Result<Value> {
        let mut out = json!({});
        match self.what.as_str() {
            "matrix" => {
                if let Some(server) = self.text("homeserver")? {
                    out["homeserver"] = json!(homeserver(&server)?);
                }
            }
            "lark" => {
                if let Some(domain) = self.one_of("domain", &["feishu", "lark"])? {
                    out["domain"] = json!(domain);
                }
            }
            "imessage" => {
                if let Some(handles) = self.choose.get("handles").filter(|h| !h.is_null()) {
                    let texts = texts(handles);
                    if texts.is_empty() || texts.len() > 8 || handles.as_array().is_none_or(|a| a.len() != texts.len())
                    {
                        return Err(Error::invalid(
                            "choose.handles must be a list of 1 to 8 phone numbers or email addresses.",
                        ));
                    }
                    out["handles"] = json!(texts.iter().map(|h| handle(h)).collect::<Result<Vec<_>>>()?);
                }
            }
            "wechat" => {
                self.flag("existing_binding")?;
            }
            _ => {}
        }
        if let Some(project) = &self.project
            && matches!(self.what.as_str(), "matrix" | "lark" | "wechat" | "imessage")
        {
            out["project"] = json!(crate::core::projects::require(self.app, project)?);
        }
        Ok(out)
    }

    /// The first chat that the bot sees but that belongs to no space.
    pub(super) fn place(&self, plan: &mut Plan, block: &Arc<dyn Block>, status: &Value) -> Result<()> {
        let cfg = block.cfg();
        let (label, title, space) = match self.what.as_str() {
            "discord" => {
                let guilds = status["discovered"]["guilds"].as_array();
                let Some(guild) = guilds.into_iter().flatten().find(|g| g["space"].is_null()) else { return Ok(()) };
                let Some(guild_id) = id(&guild["id"]) else { return Ok(()) };
                let title = guild["name"].as_str().unwrap_or(&guild_id).to_string();
                let mut space = json!({"guild_id": guild_id});
                if let Some(owner) = id(&guild["owner_id"]) {
                    space["owner_ids"] = json!([owner]);
                }
                (self.free_label(cfg, &title, "server"), title, space)
            }
            "telegram" | "lark" => {
                let seen = status["setup"]["seen_chats"].as_array();
                let group = |c: &&Value| !matches!(c["type"].as_str(), Some("private" | "p2p"));
                let Some(chat) = seen.into_iter().flatten().find(group) else { return Ok(()) };
                let Some(chat_id) = id(&chat["id"]) else { return Ok(()) };
                let used = cfg.get("spaces").and_then(Value::as_object).into_iter().flatten();
                if used
                    .flat_map(|(_, s)| s["chats"].as_array().into_iter().flatten())
                    .filter_map(id)
                    .any(|c| c == chat_id)
                {
                    return Ok(());
                }
                let title = chat["title"].as_str().unwrap_or(&chat_id).to_string();
                let chats = match chat_id.parse::<i64>() {
                    Ok(number) => json!([number]),
                    Err(_) => json!([chat_id]),
                };
                let label = if self.what == "lark" {
                    let slug: String = crate::util::slugify(&title).chars().take(30).collect();
                    self.free_label(cfg, &format!("group-{slug}"), "group")
                } else {
                    self.free_label(cfg, &title, "group")
                };
                (label, title, json!({"chats": chats}))
            }
            _ => return Ok(()),
        };
        // The caller will work in this space, so the approval gives it access as well.
        let mut settings = json!({"spaces": {&label: space}});
        let agents = cfg.get("agents").and_then(|a| a.get(&self.who.agent)).cloned().unwrap_or_default();
        if agents != "*" {
            let mut labels = texts(&agents);
            labels.push(label.clone());
            settings["agents"] = json!({&self.who.agent: labels});
        }
        let title = crate::util::clip(&crate::text::field(&title), 80);
        let link = self.approval(&cfg.name, &format!("Use {title} as {label}"), settings)?;
        plan.next(
            Step::person(format!(
                "Open this link to connect the chat \"{title}\" and give {} access to it.",
                self.who.agent
            ))
            .link(link),
        );
        Ok(())
    }

    fn free_label(&self, cfg: &config::BlockCfg, title: &str, fallback: &str) -> String {
        let slug: String = crate::util::slugify(title).chars().take(36).collect();
        let slug = match slug.trim_matches('-') {
            "" => fallback.to_string(),
            slug => slug.to_string(),
        };
        let taken = |l: &str| cfg.get("spaces").is_some_and(|s| s.get(l).is_some());
        if !taken(&slug) {
            return slug;
        }
        (2..100).map(|n| format!("{slug}-{n}")).find(|l| !taken(l)).unwrap_or(slug)
    }

    /// A space without an owner: the person who wrote to the bot last is most likely the owner.
    pub(super) fn name_owner(&self, plan: &mut Plan, block: &Arc<dyn Block>, status: &Value) -> Result<()> {
        let spaces = status["spaces"].as_object().into_iter().flatten();
        let Some((label, _)) = spaces.into_iter().find(|(_, s)| s["owners"] == 0) else { return Ok(()) };
        let sender = match self.what.as_str() {
            "discord" => status["discovered"]["dm_users"].get(0).cloned(),
            "telegram" | "lark" => {
                let seen = status["setup"]["seen_chats"].as_array().into_iter().flatten();
                seen.into_iter().find(|c| matches!(c["type"].as_str(), Some("private" | "p2p"))).cloned()
            }
            _ => return Ok(()),
        };
        let person = sender.as_ref().and_then(|s| id(&s["user_id"]).or_else(|| id(&s["id"])));
        let (Some(sender), Some(person)) = (sender, person) else { return Ok(()) };
        let name = sender["name"].as_str().or(sender["title"].as_str()).unwrap_or(&person);
        let name = crate::util::clip(&crate::text::field(name), 80);
        let title = format!("{name} ({person}) is the owner in {label}");
        let link = self.approval(&block.cfg().name, &title, json!({"spaces": {label: {"owner_ids": [person]}}}))?;
        let text = format!(
            "{name} ({person}) wrote to the bot last. If that is you, open this link. Messages from this account then count \
             as the owner's."
        );
        plan.next(Step::person(text).link(link));
        Ok(())
    }

    pub(super) fn finishing_touches(&self, plan: &mut Plan, block: &Arc<dyn Block>, status: &Value) {
        let ready = plan.next.iter().all(Step::is_optional);
        let spaces = status["spaces"].as_object();
        let space = spaces.and_then(|s| s.iter().find(|(_, s)| s["default_target"].is_null())).map(|(label, _)| label);
        if let Some(space) = space
            && (self.what != "telegram" || ready)
        {
            let arguments = json!({"block": block.cfg().name, "space": space, "chat": "", "target": "<chosen target>"});
            plan.next(
                Step::you("Ask who should answer in this chat by default, and set it. targets lists the choices.")
                    .call("chat_main_set", arguments)
                    .set("main", true)
                    .optional(),
            );
        }
        if self.what == "imessage" && ready {
            plan.next(Step::person("Text the Mac from your iPhone to test.").optional());
        }
        let avatar = &status["avatar"];
        if avatar.is_object() && avatar["file"].is_null() && avatar["applied"] != true {
            plan.next(
                Step::person("Give the bot a picture on this page.")
                    .link(format!("{}/connections/{}", self.base(), self.what))
                    .optional(),
            );
        }
    }

    /// False while the tokens of the first workspace are missing.
    fn slack_ready(&self, plan: &mut Plan, block: &Arc<dyn Block>, status: &Value) -> Result<bool> {
        let configured = |v: Option<&Value>| v.and_then(Value::as_object).is_some_and(|m| !m.is_empty());
        if configured(status.get("workspaces")) || configured(block.cfg().get("workspaces")) {
            plan.done("A Slack workspace is connected.");
            return Ok(true);
        }
        plan.next(
            Step::person(
                "Open this link to create the Slack app with everything filled in. Choose the workspace, create the app and \
                 install it. Under Basic Information, create an app-level token with the scope connections:write.",
            )
            .link(slack_app_link()),
        );
        let link = self.claim(
            &block.cfg().name,
            "Slack tokens",
            &[
                ("SLACK_APP_TOKEN", "App-level token (xapp-...)", Kind::Token),
                ("SLACK_BOT_TOKEN", "Bot token (xoxb-...)", Kind::Token),
            ],
            json!({"agent": self.who.agent}),
        )?;
        plan.next(
            Step::person(
                "Paste the app-level token and the bot token on this page. The bot token is under Install App.",
            )
            .link(link),
        );
        plan.next(
            Step::person(
                "To let agents read or post with your own Slack account, paste the user token on this page as well.",
            )
            .link(self.claim(
                &block.cfg().name,
                "Slack user token",
                &[("SLACK_USER_TOKEN", "User token (xoxp-...)", Kind::Token)],
                json!({"agent": self.who.agent}),
            )?)
            .optional(),
        );
        Ok(false)
    }

    fn imessage(&self, plan: &mut Plan, block: &Arc<dyn Block>, status: &Value) -> Result<()> {
        let devices = crate::companion_server::devices(self.app)?;
        let offers = |d: &&crate::companion_server::Device| {
            d.manifest["capabilities"].as_array().is_some_and(|c| c.iter().any(|c| c["id"] == "imessage"))
        };
        let granted = devices.iter().any(|d| d.grants.iter().any(|g| g == "imessage"));
        if granted {
            plan.done("crabwire Companion on the Mac may use iMessage.");
        } else if let Some(mac) = devices.iter().find(offers) {
            plan.next(
                Step::person(format!("On this page, allow {} to use iMessage.", mac.name))
                    .link(format!("{}/connections", self.base())),
            );
        } else {
            plan.next(
                Step::person(format!(
                    "On the Mac that is signed in to Messages, install crabwire Companion and pair it. It asks for a code from \
                     {}/connections.",
                    self.base()
                ))
                .snippet(format!("crabwire companion connect {} --cap imessage", self.base())),
            );
        }
        let handles = texts(&status["setup"]["handles"]);
        if handles.is_empty() && block.cfg().get("handles").and_then(Value::as_array).is_none_or(Vec::is_empty) {
            plan.next(
                Step::you("Ask for the phone numbers or email addresses that the owner uses for iMessage.")
                    .again(self, json!({"handles": ["+15550100"]})),
            );
        } else {
            plan.done("The owner's iMessage addresses are saved.");
        }
        if granted && status["connected"] != true {
            let reason = texts(&status["missing"]).into_iter().find(|m| !m.starts_with("Start crabwire Companion"));
            plan.next(Step::person(reason.unwrap_or_else(|| {
                "On the Mac, open System Settings, Privacy & Security, Full Disk Access, and turn it on for crabwire Companion."
                    .into()
            })));
        }
        Ok(())
    }
}

fn homeserver(text: &str) -> Result<String> {
    let bad = || Error::invalid("choose.homeserver must be an https address such as https://matrix.example.org.");
    if text.contains(['?', '#', '\\', '@']) || text.contains(char::is_whitespace) {
        return Err(bad());
    }
    let url = url::Url::parse(text).map_err(|_| bad())?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !(url.scheme() == "http" && local) || url.host_str().is_none() {
        return Err(bad());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// A phone number as `+<digits>`, or an email address in lower case.
fn handle(text: &str) -> Result<String> {
    let text = text.trim().to_lowercase();
    if let Some((user, host)) = text.split_once('@') {
        let plain =
            |s: &str| !s.is_empty() && !s.contains(['@', ',', ';', '<', '>']) && !s.contains(char::is_whitespace);
        if plain(user) && plain(host) && host.contains('.') && text.len() <= 254 {
            return Ok(text);
        }
    } else {
        let digits: String = text.chars().filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')' | '+' | '/')).collect();
        if (7..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) && !digits.starts_with('0') {
            return Ok(format!("+{digits}"));
        }
    }
    Err(Error::invalid("choose.handles takes phone numbers with country code, such as +15550100, or email addresses."))
}

fn slack_app_link() -> String {
    let user = [
        "channels:history",
        "channels:read",
        "groups:history",
        "groups:read",
        "im:history",
        "im:read",
        "mpim:history",
        "mpim:read",
        "chat:write",
        "reactions:write",
        "search:read",
        "users:read",
    ];
    let bot = [
        "commands",
        "app_mentions:read",
        "channels:history",
        "channels:read",
        "groups:history",
        "groups:read",
        "im:history",
        "im:read",
        "im:write",
        "chat:write",
        "chat:write.customize",
        "reactions:write",
        "users:read",
    ];
    let manifest = json!({
        "display_information": {"name": "crabwire", "description": "Your agents in Slack"},
        "features": {
            "app_home": {"messages_tab_enabled": true, "messages_tab_read_only_enabled": false},
            "bot_user": {"display_name": "crabwire", "always_online": true},
            "slash_commands": [{"command": "/crabwire", "description": "Choose who answers here", "should_escape": false}],
        },
        "oauth_config": {"scopes": {"bot": bot, "user": user}},
        "settings": {
            "event_subscriptions": {
                "bot_events": ["app_mention", "message.channels", "message.groups", "message.im"],
            },
            "interactivity": {"is_enabled": true},
            "socket_mode_enabled": true,
            "token_rotation_enabled": false,
        },
    });
    let text = manifest.to_string();
    let encoded = percent_encoding::utf8_percent_encode(&text, percent_encoding::NON_ALPHANUMERIC);
    format!("https://api.slack.com/apps?new_app=1&manifest_json={encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_and_homeservers() {
        assert_eq!(handle("+1 (555) 010-0100").unwrap(), "+15550100100");
        assert_eq!(handle("Me@Example.org").unwrap(), "me@example.org");
        for bad in ["", "12", "me@", "0044123456789", "call me"] {
            assert!(handle(bad).is_err(), "{bad}");
        }
        assert_eq!(homeserver("https://m.example/").unwrap(), "https://m.example");
        assert_eq!(homeserver("http://localhost:8008").unwrap(), "http://localhost:8008");
        for bad in ["http://m.example", "m.example", "https://u@m.example", "https://m.example?x=1", "file:///x"] {
            assert!(homeserver(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn slack_link_carries_a_manifest() {
        let url = url::Url::parse(&slack_app_link()).unwrap();
        let (_, manifest) = url.query_pairs().find(|(k, _)| k == "manifest_json").unwrap();
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(manifest["settings"]["socket_mode_enabled"], true);
        assert_eq!(manifest["oauth_config"]["scopes"]["bot"].as_array().unwrap().len(), 13);
        assert_eq!(manifest["oauth_config"]["scopes"]["user"].as_array().unwrap().len(), 12);
    }
}
