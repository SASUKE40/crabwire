use super::*;
use crate::app::App;

fn app_with(root: Value) -> SharedApp {
    App::for_tests(config::test_config(root))
}

fn owner() -> Caller {
    Caller { agent: "claude".into(), auth: AuthKind::Key, owner: true, ..Caller::system("mcp") }
}

async fn ask(app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
    call(app, who, "connect", args).await.map(|out| out.structured)
}

#[tokio::test]
async fn unknown_kinds_list_the_known_ones() {
    let out = ask(&app_with(json!({})), &owner(), json!({"what": "fax"})).await.unwrap();
    assert_eq!(out["what"], "unknown");
    assert!(out["kinds"].as_array().unwrap().contains(&json!("slack")));
    assert!(out["guides"].as_array().unwrap().contains(&json!("setup-slack")));
}

#[tokio::test]
async fn an_mcp_client_needs_a_name_first() {
    let app = app_with(json!({}));
    let out = ask(&app, &owner(), json!({"what": " MCP-Client "})).await.unwrap();
    assert_eq!((&out["what"], &out["complete"]), (&json!("mcp-client"), &json!(false)));
    assert_eq!(out["done"], json!(["MCP URL: https://crabwire.example.com/mcp.", "OAuth sign-in: available."]));
    assert_eq!(out["guide"], json!({"prompt": "setup-mcp-client", "resource": "crabwire://setup/mcp-client"}));
    let step = &out["next"][0];
    assert_eq!(step["by"], "you");
    assert_eq!(
        step["call"],
        json!({"tool": "connect", "arguments": {"what": "mcp-client", "choose": {"agent": "<agent name>"}}})
    );

    let out = ask(&app, &owner(), json!({"what": "mcp-client", "choose": {"agent": "Laptop"}})).await.unwrap();
    assert_eq!(out["next"][0]["call"]["tool"], "connect_code");
    assert_eq!(out["next"][0]["call"]["arguments"]["agent"], "laptop");
    let text = out.to_string();
    assert!(text.contains("https://crabwire.example.com/connect") && text.contains("<key>"));
}

#[tokio::test]
async fn coding_agents_sign_in_where_they_can() {
    let app = app_with(json!({"public_url": "http://localhost:8787"}));
    let codex = ask(&app, &owner(), json!({"what": "coding-agent", "choose": {"agent": "codex"}})).await.unwrap();
    assert_eq!(codex["next"][0]["snippet"], "[mcp_servers.crabwire]\nurl = \"http://localhost:8787/mcp\"");
    assert!(codex["next"][1]["do"].as_str().unwrap().contains("codex mcp login crabwire"));
    assert_eq!(codex["complete"], false);

    let claude = ask(&app, &owner(), json!({"what": "claude-code"})).await.unwrap();
    assert_eq!(claude["what"], "coding-agent");
    let command = "claude mcp add --transport http --scope user crabwire http://localhost:8787/mcp";
    assert_eq!(claude["next"][0]["snippet"], command);

    // Over plain HTTP elsewhere there is no sign-in, so a key it is.
    let app = app_with(json!({"public_url": "http://crabwire.lan"}));
    let codex = ask(&app, &owner(), json!({"what": "coding-agent", "choose": {"agent": "codex"}})).await.unwrap();
    assert_eq!(codex["next"][0]["call"]["tool"], "connect_code");
    let gemini = ask(&app, &owner(), json!({"what": "gemini-cli"})).await.unwrap();
    assert!(gemini.to_string().contains("serverUrl"));
}

#[tokio::test]
async fn hosted_apps_need_a_public_address() {
    for url in ["http://localhost:8787", "http://crabwire.lan"] {
        let out = ask(&app_with(json!({"public_url": url})), &owner(), json!({"what": "chatgpt"})).await.unwrap();
        assert_eq!(out["next"].as_array().unwrap().len(), 1);
        assert!(out["next"][0]["do"].as_str().unwrap().contains("HTTPS"));
    }
    let out = ask(&app_with(json!({})), &owner(), json!({"what": "chatgpt"})).await.unwrap();
    assert_eq!(out["next"][0]["snippet"], "https://crabwire.example.com/mcp");
}

#[tokio::test]
async fn openclaw_reads_the_key_from_its_environment() {
    let out = ask(&app_with(json!({})), &owner(), json!({"what": "openclaw"})).await.unwrap();
    assert!(out.to_string().contains("Bearer ${CRABWIRE_KEY}"));
    assert_eq!(out["next"][0]["call"]["arguments"], json!({"agent": "openclaw", "client": "openclaw"}));
}

#[tokio::test]
async fn choices_are_checked_and_never_repeated() {
    let app = app_with(json!({}));
    for (args, part) in [
        (json!({"what": "claude-project", "choose": {"token": "sk-ant-oat01-secret"}}), "private link"),
        (json!({"what": "slack", "choose": {"bot_token": "xoxb-secret"}}), "takes nothing"),
        (json!({"what": "coding-agent", "choose": {"agent": "secret"}}), "one of"),
        (json!({"what": "mcp-client", "choose": {"agent": "Not A Name"}}), "lowercase"),
        (json!({"what": "github", "choose": {"credential": "secret"}}), "app, pat"),
        (json!({"what": "grok-bot", "choose": {"replace": "url", "auth": "key"}}), "only name and"),
        (json!({"what": "imessage", "choose": {"handles": ["secret"]}}), "phone numbers"),
        (json!({"what": "cursor", "choose": {"account": "bc-SECRET"}}), "UUID"),
        (json!({"what": "dots", "choose": {"dot": "!!"}}), "letter or digit"),
    ] {
        let e = ask(&app, &owner(), args.clone()).await.unwrap_err();
        assert!(e.message.contains(part), "{args}: {}", e.message);
        for value in ["xoxb", "oat01", "'secret'", "bc-SECRET", "Not A Name"] {
            assert!(!e.message.contains(value), "{}", e.message);
        }
    }
}

#[tokio::test]
async fn an_agent_connects_to_all_projects() {
    let app = app_with(json!({}));
    let limited = json!({"what": "mcp-client", "choose": {"agent": "scout", "project": "web"}});
    assert!(ask(&app, &owner(), limited).await.is_err());
    let args = json!({"what": "mcp-client", "project": "web", "choose": {"agent": "scout"}});
    let out = ask(&app, &owner(), args).await.unwrap();
    assert!(!out["next"].to_string().contains("web"), "{out}");
    let args = json!({"what": "coding-agent", "project": "web", "choose": {"agent": "codex"}});
    assert_eq!(ask(&app, &owner(), args.clone()).await.unwrap()["complete"], false);
    let sql = "INSERT INTO oauth_clients VALUES ('c','dynamic','Codex','[]','none',NULL,'codex',0,NULL);
         INSERT INTO oauth_tokens VALUES ('h','refresh','f','c','codex','https://crabwire.example.com/mcp',0,1e12,NULL)";
    app.store.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
    let out = ask(&app, &owner(), args).await.unwrap();
    assert_eq!(out["complete"], true);
}

#[tokio::test]
async fn others_only_read() {
    let app = app_with(json!({}));
    let codex = Caller { agent: "codex".into(), owner: false, ..owner() };
    let own = ask(&app, &codex, json!({"what": "codex"})).await.unwrap();
    assert_eq!((&own["complete"], &own["state"]), (&json!(true), &json!("connected")));
    assert_eq!(own["next"], json!([]));
    let other = ask(&app, &codex, json!({"what": "slack"})).await.unwrap();
    assert_eq!((&other["next"][0]["by"], &other["complete"]), (&json!("person"), &json!(false)));

    let mut limited = owner();
    limited.limits.tools = Some(vec!["connect".into()]);
    let out = ask(&app, &limited, json!({"what": "slack"})).await.unwrap();
    assert!(out["next"][0]["do"].as_str().unwrap().starts_with("Ask the owner"));
}

#[tokio::test]
async fn webhooks_and_simple_kinds() {
    let app = app_with(json!({}));
    let out = ask(&app, &owner(), json!({"what": "webhook"})).await.unwrap();
    assert_eq!(out["next"][0]["call"]["tool"], "webhook_create");
    let out = ask(&app, &owner(), json!({"what": "cloud-session"})).await.unwrap();
    assert_eq!(out["next"][0]["call"]["tool"], "cloud_session_register");
    let out = ask(&app, &owner(), json!({"what": "cloudflare"})).await.unwrap();
    assert!(out["next"][0]["link"].as_str().unwrap().starts_with("https://developers.cloudflare.com/"));
}

#[tokio::test]
async fn only_the_claim_page_saves_settings() {
    let app = app_with(json!({}));
    let args = json!({"names": ["x"], "data": {"block": "discord", "settings": {}}});
    assert_eq!(call(&app, &owner(), "__claimed", args).await.unwrap_err().status, 404);
    // A link without settings has nothing to do.
    assert!(call(&app, &Caller::system("console"), "__claimed", json!({"data": null})).await.is_ok());
}

#[test]
fn every_kind_has_a_guide_and_a_plan() {
    let app = app_with(json!({}));
    let guides = guides(&app);
    assert_eq!(guides.len(), guides::KINDS.len());
    let mut names: Vec<_> = guides.iter().map(|g| &g.0).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), guides.len());
    for (name, title, text) in &guides {
        let kind = name.strip_prefix("setup-").unwrap();
        assert!(title.starts_with("Set up "), "{title}");
        assert!(text.contains(&format!("connect(what=\"{kind}\")")), "{name}");
        // An alias would answer under another name than its guide.
        if kind != "coding-agent" {
            assert_eq!(canonical(kind, &mut Map::new()), kind);
        }
    }
}

/// An app with these blocks and environment variables.
fn app_env(blocks: Value, env: &[(&str, &str)]) -> SharedApp {
    let root = json!({"public_url": "https://crabwire.example.com", "blocks": blocks});
    App::for_tests(config::Config::from_value(root, env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()))
}

/// What the private page behind a step does.
fn page(step: &Value) -> Value {
    serde_json::from_str(step["link"].as_str().expect("a link")).unwrap()
}

fn setup<'a>(app: &'a SharedApp, who: &'a Caller, what: &str) -> Setup<'a> {
    let base = app.cfg.public_url();
    Setup { app, who, what: what.into(), project: None, choose: Map::new(), base }
}

#[tokio::test]
async fn a_block_is_turned_on_by_the_owner() {
    let app = app_with(json!({}));
    for (what, block) in [
        ("discord", "discord"),
        ("slack", "slack"),
        ("github", "github"),
        ("claude-project", "claude-routine"),
        ("capy-captain", "capy"),
        ("amp-cloud", "amp-cloud"),
        ("wechat", "wechat"),
    ] {
        let out = ask(&app, &owner(), json!({"what": what})).await.unwrap();
        assert_eq!(out["next"].as_array().unwrap().len(), 1, "{what}");
        let page = page(&out["next"][0]);
        assert_eq!((&page["owner"], &page["data"]["block"]), (&json!("connect"), &json!(block)), "{what}");
        assert_eq!(page["data"]["settings"], json!({"use": block, "enabled": true}));
    }
    let amp = ask(&app, &owner(), json!({"what": "amp", "choose": {"delivery": "cloud"}})).await.unwrap();
    assert_eq!(page(&amp["next"][0])["data"]["block"], "amp-cloud");
    let matrix = ask(&app, &owner(), json!({"what": "matrix"})).await.unwrap();
    assert!(matrix["next"][0]["call"]["arguments"]["choose"]["homeserver"].is_string());
    let args = json!({"what": "matrix", "choose": {"homeserver": "https://m.example/"}});
    let matrix = ask(&app, &owner(), args).await.unwrap();
    assert_eq!(page(&matrix["next"][0])["data"]["settings"]["homeserver"], "https://m.example");
}

#[tokio::test]
async fn a_missing_token_comes_first_and_alone() {
    let out = ask(&app_env(json!({"discord": {}}), &[]), &owner(), json!({"what": "discord"})).await.unwrap();
    assert_eq!(out["next"].as_array().unwrap().len(), 1);
    let page = page(&out["next"][0]);
    assert_eq!((&page["owner"], &page["fields"]), (&json!("discord"), &json!(["DISCORD_BOT_TOKEN"])));
}

#[tokio::test]
async fn a_new_server_is_placed_and_shared_with_the_caller() {
    let app = app_env(json!({"discord": {}}), &[]);
    let who = owner();
    let setup = setup(&app, &who, "discord");
    let block = setup.block("discord").unwrap();
    let status = json!({
        "discovered": {
            "guilds": [
                {"id": "1", "name": "Old", "space": "old"},
                {"id": "2", "name": "Acme Team!", "owner_id": "9", "space": null},
            ],
            "dm_users": [{"id": "77", "name": "Jo"}],
        },
        "spaces": {"old": {"owners": 0, "default_target": null}},
    });
    let mut plan = Plan::default();
    setup.place(&mut plan, block, &status).unwrap();
    setup.name_owner(&mut plan, block, &status).unwrap();
    setup.finishing_touches(&mut plan, block, &status);
    assert_eq!(
        page(&plan.next[0].0)["data"]["settings"],
        json!({"spaces": {"acme-team": {"guild_id": "2", "owner_ids": ["9"]}}, "agents": {"claude": ["acme-team"]}})
    );
    assert_eq!(page(&plan.next[1].0)["data"]["settings"], json!({"spaces": {"old": {"owner_ids": ["77"]}}}));
    let main = &plan.next[2];
    assert!(main.is_optional());
    assert_eq!(
        main.0["call"]["arguments"],
        json!({"block": "discord", "space": "old", "chat": "", "target": "<chosen target>"})
    );
}

#[tokio::test]
async fn telegram_offers_the_default_target_last() {
    let app = app_env(json!({"telegram": {}}), &[]);
    let who = owner();
    let setup = setup(&app, &who, "telegram");
    let block = setup.block("telegram").unwrap();
    let seen = json!([{"id": 5, "title": "Jo", "type": "private"}, {"id": -100, "title": "Team", "type": "group"}]);
    let status = json!({"setup": {"seen_chats": seen}, "spaces": {"default": {"owners": 1, "default_target": null}}});
    let mut plan = Plan::default();
    setup.place(&mut plan, block, &status).unwrap();
    setup.finishing_touches(&mut plan, block, &status);
    assert_eq!(plan.next.len(), 1);
    assert_eq!(page(&plan.next[0].0)["data"]["settings"]["spaces"], json!({"team": {"chats": [-100]}}));
    let mut plan = Plan::default();
    setup.finishing_touches(&mut plan, block, &status);
    assert_eq!(plan.next[0].0["call"]["tool"], "chat_main_set");
}

#[tokio::test]
async fn github_asks_for_secret_and_credential() {
    let app = app_env(json!({"github": {}}), &[]);
    let out = ask(&app, &owner(), json!({"what": "github"})).await.unwrap();
    assert_eq!(page(&out["next"][0])["fields"], json!(["GITHUB_WEBHOOK_SECRET"]));
    assert_eq!(out["next"][1]["snippet"], "https://crabwire.example.com/github/webhook");
    assert_eq!(page(&out["next"][2])["fields"], json!(["GITHUB_APP_ID", "GITHUB_APP_PRIVATE_KEY"]));

    let env = [("GITHUB_WEBHOOK_SECRET", "0123456789abcdef"), ("GITHUB_TOKEN", "ghp_0123456789abcdef")];
    let app = app_env(json!({"github": {}}), &env);
    assert_eq!(ask(&app, &owner(), json!({"what": "github"})).await.unwrap()["complete"], true);
    let args = json!({"what": "github", "choose": {"credential": "pat", "replace": "secret"}});
    let out = ask(&app, &owner(), args).await.unwrap();
    assert_eq!(page(&out["next"][0])["fields"], json!(["GITHUB_TOKEN"]));
}

#[tokio::test]
async fn grok_routines() {
    let app = app_with(json!({}));
    let out = ask(&app, &owner(), json!({"what": "grok-bot"})).await.unwrap();
    assert!(out["routine_setup"]["routine_prompt"].as_str().unwrap().starts_with("You are grok."));
    assert_eq!(out["next"][1]["choices"], json!([{"auth": "key"}, {"auth": "signature"}]));
    let args = json!({"what": "grok-bot", "choose": {"name": "daily", "auth": "signature"}});
    let out = ask(&app, &owner(), args).await.unwrap();
    assert_eq!(page(&out["next"][0])["data"]["settings"]["routines"], json!({"daily": {"auth": "signature"}}));

    let routines = json!({"grok-routine": {"routines": {"daily": {"auth": "key"}}}});
    let app = app_env(routines, &[("GROK_ROUTINE_DAILY_URL", "https://grok.example/hook")]);
    let args = json!({"what": "grok-bot", "choose": {"name": "daily"}});
    let out = ask(&app, &owner(), args).await.unwrap();
    assert_eq!(page(&out["next"][1])["fields"], json!(["GROK_ROUTINE_DAILY_SECRET"]));
    let args = json!({"what": "grok-bot", "choose": {"name": "daily", "auth": "signature"}});
    assert!(ask(&app, &owner(), args).await.unwrap_err().message.contains("cannot be changed"));
}

/// A bot has one webhook. Without a name `connect` goes on with it, and it stops belonging to a project.
#[tokio::test]
async fn a_grok_bot_has_one_webhook_for_all_projects() {
    let app = app_env(json!({"grok-routine": {"routines": {"grok-shark": {"auth": "key", "project": "shark"}}}}), &[]);
    let woken =
        |p: Option<&str>| crate::core::wakes::routine_for(&app, "grok", p).unwrap().map(|r| (r.name, r.project));
    assert_eq!(woken(Some("shark")), Some(("grok-shark".into(), Some("shark".into()))));
    assert_eq!(woken(None), Some(("grok-shark".into(), None)));
    assert_eq!(woken(Some("other")), Some(("grok-shark".into(), None)));
    let both = json!({"webhook_url": "https://example.com/hook", "webhook_secret": "s-1"});
    let out = ask(&app, &owner(), json!({"what": "grok-bot", "choose": both})).await.unwrap();
    assert_eq!(out["next"][0]["call"]["arguments"]["to"], "agent:grok", "{out}");
    assert_eq!(claims::secret(&app, "GROK_ROUTINE_GROK_SHARK_SECRET").as_deref(), Some("s-1"));
}

#[tokio::test]
async fn an_agent_enters_the_webhook_itself() {
    let app = app_env(json!({"grok-routine": {"routines": {"daily": {"auth": "key"}}}}), &[]);
    let ask = async |choose: Value| ask(&app, &owner(), json!({"what": "grok-bot", "choose": choose})).await;
    let secret = |name: &str| claims::secret(&app, &format!("GROK_ROUTINE_DAILY_{name}"));
    let bad = json!({"name": "daily", "webhook_url": "https://10.0.0.1/hook", "webhook_secret": "s-1"});
    assert!(ask(bad).await.is_err());
    assert_eq!((secret("URL"), secret("SECRET")), (None, None), "all or nothing");

    let both = json!({"name": "daily", "webhook_url": "https://example.com/hook", "webhook_secret": "s-1"});
    let out = ask(both.clone()).await.unwrap();
    assert_eq!(out["next"][0]["call"]["tool"], "send", "{out}");
    assert!(!out.to_string().contains("s-1"));
    assert_eq!(secret("SECRET").as_deref(), Some("s-1"));
    ask(both).await.unwrap();
    assert!(ask(json!({"name": "daily", "webhook_secret": "s-2"})).await.unwrap_err().message.contains("replace"));
    ask(json!({"name": "daily", "webhook_secret": "s-2", "replace": "secret"})).await.unwrap();
    assert_eq!(secret("SECRET").as_deref(), Some("s-2"));
    assert!(ask(json!({"name": "daily", "webhook_url": "https://example.com/x", "replace": "secret"})).await.is_err());
}

#[tokio::test]
async fn any_agent_can_save_the_webhook_that_wakes_it() {
    let app = app_env(json!({"grok-routine": {"routines": {}}}), &[]);
    let who = Caller { agent: "hark".into(), ..owner() };
    let connect = async |choose: Value| ask(&app, &who, json!({"what": "wake", "choose": choose})).await.unwrap();
    let out = connect(json!({})).await;
    assert_eq!((&out["complete"], &out["next"][0]["call"]["arguments"]["what"]), (&json!(false), &json!("wake")));
    assert!(out["routine_setup"].is_null());

    let url = json!({"webhook_url": "https://example.com/start"});
    connect(url.clone()).await;
    let saved = |app: &SharedApp| serde_json::to_string(&config::stored_blocks(&app.store).unwrap()).unwrap();
    assert!(saved(&app).contains("hark"), "{}", saved(&app));

    // After the reload that follows.
    let row = json!({"routines": {"hark": {"auth": "key"}}});
    let app = app_env(json!({"grok-routine": row}), &[]);
    config::save_block(&app, "grok-routine", row).unwrap();
    let out = ask(&app, &who, json!({"what": "wake", "choose": url})).await.unwrap();
    let woken = |agent: &str| crate::core::wakes::routine_for(&app, agent, Some("site")).unwrap().map(|r| r.name);
    assert_eq!((woken("hark").as_deref(), woken("grok")), (Some("hark"), None), "{out}");
    assert_eq!(out["next"][0]["call"]["arguments"]["to"], "agent:hark");
    assert!(claims::secret(&app, "GROK_ROUTINE_HARK_SECRET").is_some_and(|key| key.len() == 32), "a key of its own");

    let private = json!({"what": "wake", "choose": {"webhook_url": "http://127.0.0.1/x", "replace": "url"}});
    assert!(ask(&app, &who, private).await.is_err());
    let guest = Caller { owner: false, ..who.clone() };
    let out = ask(&app, &guest, json!({"what": "wake"})).await.unwrap();
    assert!(out["next"][0]["do"].as_str().unwrap().contains("owner access"));

    app.store
        .with(|c| {
            let sql =
                "INSERT INTO oauth_tokens (hash, kind, family, client_id, agent, resource, created_at, expires_at)
                       VALUES ('h', 'access', 'h', 'h', 'hark', '', 0, 9e9)";
            Ok(c.execute(sql, [])?)
        })
        .unwrap();
    crate::core::pairing::remove(&app, &owner(), "hark").unwrap();
    assert!(woken("hark").is_none() && !saved(&app).contains("hark"));
    assert!(claims::secret(&app, "GROK_ROUTINE_HARK_URL").is_none());
}

#[tokio::test]
async fn a_grok_bot_gets_its_name_and_its_routine() {
    let routines = json!({"grok-routine": {"routines": {"daily": {"auth": "key"}}}});
    let app = app_env(routines, &[]);
    let cursor = "cursor-8e458e3e8e75";
    let sign_in = |id: &str, agent: &str| {
        let sql = "INSERT INTO oauth_clients (id, kind, name, redirect_uris, auth_method, agent, created_at)
                   VALUES (?1, 'dynamic', 'Cursor', '[]', 'none', ?2, 0)";
        let token = "INSERT INTO oauth_tokens (hash, kind, family, client_id, agent, resource, created_at, expires_at)
                     VALUES (?1, 'access', ?1, ?1, ?2, '', 0, 9e9)";
        app.store.with(|c| Ok(c.execute(sql, [id, agent])? + c.execute(token, [id, agent])?)).unwrap();
        Caller { agent: agent.into(), auth: AuthKind::Oauth, ..owner() }
    };
    let bot = sign_in("a", cursor);
    let args = json!({"what": "grok-bot", "choose": {"name": "daily"}});
    let out = ask(&app, &bot, args.clone()).await.unwrap();
    assert!(out["routine_setup"]["routine_prompt"].as_str().unwrap().starts_with("You are grok-bot."));
    let agent = || crate::blocks::grok_routine::console_rows(&app).unwrap()[0]["agent"].take();
    assert_eq!(agent(), "grok-bot");
    let names = || crate::core::agents::connected(&app).unwrap();
    assert_eq!(names(), ["grok-bot", "owner"]);

    // The next one has a name of its own and leaves the routine alone.
    let other = sign_in("b", "cursor");
    ask(&app, &other, args.clone()).await.unwrap();
    assert_eq!(names(), ["grok-bot", "grok-bot-2", "owner"]);
    assert_eq!(agent(), "grok-bot");
    // An agent that helps to set one up keeps its name.
    let helper = sign_in("c", "claude");
    ask(&app, &helper, args).await.unwrap();
    assert_eq!(names(), ["claude", "grok-bot", "grok-bot-2", "owner"]);
    assert_eq!(agent(), "grok-bot");

    // One that came with a code has no owner access, and hears that nothing wakes it yet.
    let paired = Caller { agent: "grok-bot".into(), auth: AuthKind::Connect, owner: false, ..owner() };
    let out = ask(&app, &paired, json!({"what": "grok-bot"})).await.unwrap();
    assert_eq!((&out["complete"], out["next"].as_array().unwrap().len()), (&json!(false), 1));
}

#[tokio::test]
async fn managed_agents_finish_with_a_test() {
    let app = app_env(json!({"antigravity-cloud": {}}), &[("GEMINI_API_KEY", "x")]);
    let out = ask(&app, &owner(), json!({"what": "antigravity-cloud"})).await.unwrap();
    assert_eq!((&out["complete"], &out["state"]), (&json!(true), &json!("connected")));
    assert_eq!(out["next"][0]["call"]["arguments"]["to"], "antigravity-cloud:session:cloud");
}
