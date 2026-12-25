use super::*;
use crate::{app::App, bus::Event};
use std::fs;
use tempfile::TempDir;

const KEY: &str = "0123456789abcdef01234567";

/// An instance directory with files, and the process environment to load it with.
struct Case {
    dir: TempDir,
    env: Env,
}

impl Case {
    fn new(yaml: &str) -> Self {
        let case = Self { dir: tempfile::tempdir().unwrap(), env: Env::new() };
        if yaml.is_empty() { case } else { case.file("config/crabwire.yaml", yaml) }
    }
    fn file(self, name: &str, text: &str) -> Self {
        let path = self.dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }
    fn var(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }
    fn with(&self, options: Options) -> Result<Config> {
        Config::load_from(&options, &self.env, self.dir.path())
    }
    fn load(&self) -> Config {
        self.with(Options::default()).unwrap()
    }
    fn fail(&self) -> String {
        let e = self.with(Options::default()).unwrap_err();
        assert_eq!((e.status, e.code), (400, "config_error"));
        e.message
    }
}

fn names(cfg: &Config) -> Vec<String> {
    cfg.blocks().into_iter().map(|b| b.name).collect()
}

#[test]
fn overlays_merge_maps_and_replace_everything_else() {
    let base = "version: 2\nturn_cap: 9\nauth: {owner_agents: [a, b], agent_owner_access: false}\nbranding: {display_name: X}\n";
    let case = Case::new(base).file("config/local.yaml", "auth: {owner_agents: [c]}\nbranding: null\n");
    let cfg = case.load();
    assert_eq!(cfg.strings("auth.owner_agents").unwrap(), ["c"]);
    assert!(!cfg.bool("auth.agent_owner_access", true));
    assert!(cfg.get("branding").is_none());
    assert_eq!(cfg.u64("turn_cap", 200), 9);

    let case = case.file("other.yaml", "turn_cap: 3\n").var("CRABWIRE_OVERLAY", "other.yaml");
    assert_eq!(case.load().u64("turn_cap", 200), 3);
    let message = case.var("CRABWIRE_OVERLAY", "gone.yaml").fail();
    assert!(message.contains("CRABWIRE_OVERLAY"), "{message}");
}

#[test]
fn broken_files_are_named_but_not_quoted() {
    for text in ["secret-word: [", "- secret-word", "secret-word"] {
        let message = Case::new(text).fail();
        assert!(message.contains("crabwire.yaml") && !message.contains("secret-word"), "{message}");
    }
    assert_eq!(names(&Case::new("# nothing here\n").load()), ["mcp", "webhook"]);
}

#[test]
fn files_are_found_in_order() {
    let case = Case::new("turn_cap: 1\n").file("elsewhere/custom.yaml", "turn_cap: 2\n");
    let named = case.dir.path().join("elsewhere/custom.yaml");
    let mut env = case.env.clone();
    env.insert("CRABWIRE_CONFIG".into(), named.to_str().unwrap().into());
    let cfg = Config::load_from(&Options::default(), &env, case.dir.path()).unwrap();
    assert_eq!((cfg.u64("turn_cap", 0), cfg.dir.as_deref()), (2, named.parent()));
    let options = Options { dir: Some(".".into()), ..Default::default() };
    assert_eq!(Config::load_from(&options, &env, case.dir.path()).unwrap().u64("turn_cap", 0), 1, "--dir wins");

    let old = Case::new("").file("config/switchboard.yaml", "turn_cap: 5\n");
    assert_eq!(old.load().u64("turn_cap", 0), 5);
}

#[test]
fn a_tunnel_makes_loopback_a_trusted_proxy() {
    let trusted = |case: Case, tunnel: bool| {
        let mut cfg = case.load();
        if tunnel {
            cfg.trust_tunnel();
        }
        cfg.root.get("trusted_proxies").cloned()
    };
    assert_eq!(trusted(Case::new("version: 2\n"), false), None);
    assert_eq!(trusted(Case::new("version: 2\n"), true), Some(json!(["127.0.0.1/32", "::1/128"])));
    assert_eq!(trusted(Case::new("trusted_proxies: []\n"), true), Some(json!([])));
    let own = Case::new("version: 2\n").var("CRABWIRE_TRUSTED_PROXIES", "10.0.0.0/8");
    assert_eq!(trusted(own, true), Some(json!(["10.0.0.0/8"])));
}

#[test]
fn public_url_rules() {
    let url = |yaml: &str, env: &str| Case::new(yaml).var("CRABWIRE_PUBLIC_URL", env).load().public_url();
    let set = |s: &str| Some(s.to_string());
    assert_eq!(url("version: 2\n", " https://a.example.com// "), set("https://a.example.com"));
    assert_eq!(url("public_url: https://b.example.com/\n", "https://a.example.com"), set("https://b.example.com"));
    assert_eq!(url("public_url: ''\n", "https://a.example.com"), None, "an empty key in the file still wins");
    assert_eq!(url("public_url: null\n", "https://a.example.com"), None);
    assert_eq!(url("public_url: http://localhost:1\n", ""), set("http://localhost:1"));
    for bad in ["http://a.example.com", "https://u@a.example.com", "https://a.example.com?x", "ftp://a.example.com"] {
        let message = Case::new(&format!("public_url: '{bad}'\n")).fail();
        assert!(message.starts_with("public_url"), "{message}");
    }

    let case = Case::new("public_url: https://a.example.com\npublic_url_aliases: https://b.example.com/\n");
    assert_eq!(case.load().public_urls(), ["https://a.example.com", "https://b.example.com"]);
    let fixed = |s: &str| Options { address: Address::Fixed(s.into()), ..Default::default() };
    assert_eq!(case.with(fixed("https://t.example.com")).unwrap().public_url(), set("https://t.example.com"));
    assert!(Case::new("public_url_aliases: [https://b.example.com]\n").fail().contains("needs a public_url"));
    assert!(
        Case::new("public_url: https://a.example.com\npublic_url_aliases: [https://a.example.com/]\n")
            .fail()
            .contains("must not repeat")
    );

    let rp = |rp: &str| format!("public_url: https://crabwire.example.com\nauth: {{passkey_rp_id: {rp}}}\n");
    assert_eq!(Case::new(&rp("Example.com")).load().str("auth.passkey_rp_id"), Some("example.com"));
    for bad in ["localhost", "ample.com", "other.org"] {
        assert!(Case::new(&rp(bad)).fail().starts_with("auth.passkey_rp_id"));
    }
    // The address that the container image sets is no place to use a passkey from, unless it is the only one.
    let in_container = |yaml: &str| Case::new(yaml).var("CRABWIRE_COMPOSE_ORIGIN", "http://localhost:8870");
    in_container(&rp("example.com")).load();
    assert!(in_container("auth: {passkey_rp_id: example.com}").fail().starts_with("auth.passkey_rp_id"));
}

#[test]
fn checks_of_the_address_wait_for_a_tunnel() {
    let case = Case::new(
        "auth: {oidc: {issuer: https://id.example.com, client_id: x, client_secret_env: S, owner_subjects: me}}\n",
    )
    .var("S", "s");
    assert!(case.fail().contains("needs a public_url"));
    assert!(case.with(Options { address: Address::Pending, ..Default::default() }).is_ok());
    let fixed = Options { address: Address::Fixed("https://t.example.com".into()), ..Default::default() };
    assert_eq!(case.with(fixed).unwrap().strings("auth.oidc.owner_subjects").unwrap(), ["me"]);
}

#[test]
fn local_address() {
    let mut cfg = Case::new("").load();
    cfg.use_local_address("127.0.0.1", 8870);
    assert_eq!(cfg.public_urls(), ["http://localhost:8870", "http://127.0.0.1:8870"]);
    cfg.use_local_address("::1", 1);
    assert_eq!(cfg.public_urls(), ["http://localhost:1", "http://[::1]:1"]);
}

#[test]
fn static_keys_and_old_names() {
    let case = Case::new("").var("CRABWIRE_KEY_CLAUDE_CODE", KEY).var("SWITCHBOARD_KEY_OWNER", KEY);
    let keys = case.load().static_keys();
    assert_eq!(keys.into_keys().collect::<Vec<_>>(), ["claude-code", "owner"]);
    let message = case.var("CRABWIRE_KEY_CODEX", &KEY[1..]).fail();
    assert!(message.starts_with("CRABWIRE_KEY_CODEX") && !message.contains(&KEY[1..]), "{message}");
}

#[test]
fn ports() {
    let port = |vars: &[(&str, &str)]| {
        let case = vars.iter().fold(Case::new(""), |c, (k, v)| c.var(k, v)).file(".env", "CRABWIRE_PORT=7001\n");
        case.load().port().map_err(|e| e.message)
    };
    assert_eq!(port(&[]), Ok(7001));
    assert_eq!(port(&[("PORT", "7002")]), Ok(7002));
    assert_eq!(port(&[("CRABWIRE_PORT", "7003")]), Ok(7003));
    for bad in ["0", "70000", "x"] {
        assert_eq!(port(&[("PORT", bad)]), Err("PORT must be a port number from 1 to 65535.".into()));
    }
    let cfg = Case::new("").load();
    assert_eq!(
        (cfg.port().unwrap(), cfg.port_from(&["PORT"], 8000).unwrap(), cfg.host()),
        (8870, 8000, "127.0.0.1".into())
    );
}

#[test]
fn env_files_can_be_left_out() {
    let case = Case::new("").file(".env", "LOG_LEVEL=DEBUG\n");
    assert_eq!(case.load().env("LOG_LEVEL"), Some("DEBUG"));
    let cfg = case.with(Options { no_env_file: true, ..Default::default() }).unwrap();
    assert_eq!(cfg.env("LOG_LEVEL"), None);
}

#[test]
fn setup_codes() {
    for good in ["ab".repeat(32), format!("{}=", "A".repeat(43))] {
        Case::new("").var("CRABWIRE_SETUP_CODE", &good).load();
    }
    for bad in ["", "AB", &"AB".repeat(32), &"A".repeat(44)] {
        let message = Case::new("").var("CRABWIRE_SETUP_CODE", bad).fail();
        assert!(message.starts_with("CRABWIRE_SETUP_CODE must"), "{message}");
    }
}

#[test]
fn caps_can_be_switched_off() {
    let cfg = Case::new("turn_cap: null\nfire_caps: {burst: null, daily: null, routines: {x: {daily: 2}}}\n").load();
    assert_eq!(cfg.u64("turn_cap", 200), 0);
    assert_eq!(cfg.root["fire_caps"]["burst"], Value::Null);
    assert!(Case::new("fire_caps: null\n").load().root["fire_caps"].is_null());
}

#[test]
fn values_are_brought_to_one_shape() {
    let cfg = Case::new(concat!(
        "auth:\n  owner_agents: Claude_Code\n  key_scopes: {My_Agent: general}\n  owner_emails: Me@Example.com\n",
        "  source_names: {.Example.COM: My_Tool}\n  inbox_keys: {tray: codex}\n",
        "modes: {default: off, projects: {web: false, app: {mode: work, actions: label}}}\n",
        "blocks: {slack: {dm_mode: false, spaces: {main: {mode: off, channels: {C1: false}}}}}\n",
        "trusted_proxies: [10.1.2.3/8, 127.0.0.1]\n",
    ))
    .load();
    assert_eq!(cfg.strings("auth.owner_agents").unwrap(), ["claude-code"]);
    assert_eq!(cfg.root["auth"]["key_scopes"], json!({"my-agent": ["general"]}));
    assert_eq!(cfg.strings("auth.owner_emails").unwrap(), ["me@example.com"]);
    assert_eq!(cfg.root["auth"]["source_names"], json!({"example.com": "my-tool"}));
    assert_eq!(
        cfg.inbox_keys(),
        [("channel", "claude-code"), ("tray", "codex")].map(|(k, v)| (k.into(), v.into())).into()
    );
    assert_eq!((cfg.str("modes.default"), cfg.str("modes.projects.web")), (Some("off"), Some("off")));
    let slack = &cfg.root["blocks"]["slack"];
    assert_eq!(slack["dm_mode"], "off");
    assert_eq!(slack["spaces"]["main"], json!({"mode": "off", "channels": {"C1": "off"}}));
    assert_eq!(cfg.strings("trusted_proxies").unwrap(), ["10.0.0.0/8", "127.0.0.1/32"]);
}

#[test]
fn wrong_values_are_named() {
    for (yaml, start) in [
        ("version: 3", "version"),
        ("turn_cap: -1", "turn_cap must be"),
        ("turn_cap: true", "turn_cap must be"),
        ("turn_cap: 1.5", "turn_cap must be"),
        ("stuck_handle_s: 0", "stuck_handle_s must be"),
        ("timezone: Mars/Base", "timezone must be"),
        ("locale: tlh", "locale must be"),
        ("branding: {accent_color: red}", "branding.accent_color must be"),
        ("branding: {display_name: ''}", "branding.display_name must be"),
        ("trusted_proxies: [everyone]", "trusted_proxies must list"),
        ("fire_caps: {burst: {window_seconds: 86401}}", "fire_caps.burst.window_seconds must be"),
        ("fire_caps: {routines: {x: {daily: 0}}}", "fire_caps.routines.x.daily must be"),
        ("delivery_log: {body_seconds: 10, hash_seconds: 5}", "delivery_log.body_seconds must not"),
        ("backup: {keep: 0}", "backup.keep must be"),
        ("updates: {speed: 1}", "updates.speed is not"),
        ("updates: {channel: 1.4}", "updates.channel must be"),
        ("memory: {backup: {debounce_s: 86401}}", "memory.backup.debounce_s must be"),
        ("auth: []", "auth must be a mapping"),
        ("auth: {agent_owner_access: 'yes'}", "auth.agent_owner_access must be"),
        ("auth: {owner_agents: [my_bot], scoped_agents: [My-Bot]}", "The agent my-bot is in both"),
        ("auth: {cloudflare_access: {aud: x}}", "auth.cloudflare_access needs both"),
        (
            "auth: {cloudflare_access: {aud: x, team_domain: t.example.com}}",
            "auth.cloudflare_access needs auth.owner_emails",
        ),
        (
            "auth: {oidc: {issuer: https://x.example, client_id: a, client_secret_env: NOPE}}",
            "auth.oidc.client_secret_env names",
        ),
        ("auth: {key_scopes: {a: secret}}", "auth.key_scopes.a must list"),
        ("blocks: []", "blocks must be a mapping"),
        ("blocks: {strange: {}}", "blocks.strange has an unknown type"),
        ("blocks: {mcp: {enabled: 1}}", "blocks.mcp.enabled must be"),
        ("agents: {admin: {}}", "agents.admin is not a valid"),
        ("agents: {x: {preset: nope}}", "agents.x.preset is not"),
        ("agents: {x: {match: {cimd_patterns: ['(']}}}", "agents.x.match.cimd_patterns holds"),
        ("routes: [{match: {agent: a}}]", "routes[0].to must be"),
        ("visibility: {defaults: {room: shared}}", "visibility.defaults.room must name"),
        ("visibility: {resources: {'target:x': public}}", "visibility.resources.target:x must be"),
        ("visibility: {defaults: {tool: shared}}", "visibility.defaults.tool: Tools are always private"),
        ("visibility: {resources: {'tool:send': shared}}", "visibility.resources.tool:send: Tools are always private"),
        ("modes: {default: loud}", "modes.default must be"),
        ("modes: {projects: {web: {actions: []}}}", "modes.projects.web.mode must be"),
    ] {
        let message = Case::new(&format!("{yaml}\n")).fail();
        assert!(message.starts_with(start), "{yaml} gives {message}");
    }
}

#[test]
fn access_from_the_environment() {
    let case = Case::new("")
        .var("CLOUDFLARE_ACCESS_TEAM_DOMAIN", "https://Team.cloudflareaccess.com/")
        .var("CLOUDFLARE_ACCESS_AUD", "aud")
        .var("CRABWIRE_OWNER_EMAILS", "Me@example.com, you@example.com");
    let cfg = case.load();
    assert_eq!(cfg.str("auth.cloudflare_access.team_domain"), Some("team.cloudflareaccess.com"));
    assert_eq!(cfg.strings("auth.owner_emails").unwrap(), ["me@example.com", "you@example.com"]);
    let cfg = case.file("config/crabwire.yaml", "auth: {cloudflare_access: null}\n").load();
    assert!(cfg.get("auth.cloudflare_access").is_none());
    assert!(Case::new("").var("CLOUDFLARE_ACCESS_AUD", "x").fail().contains("both team_domain and aud"));
}

#[test]
fn blocks_from_the_file_or_the_environment() {
    let slack = |yaml: &str| Case::new(yaml).var("SLACK_BOT_TOKEN", "xoxb-1").var("SLACK_TEAM_ID", "T1").load();
    assert_eq!(names(&slack("version: 2\n")), ["mcp", "webhook", "slack"]);
    assert_eq!(names(&slack("blocks: {}\n")), ["mcp", "webhook"]);
    assert_eq!(names(&slack("blocks: null\n")), ["mcp", "webhook"]);
    let cfg = slack("blocks: {hooks: {use: webhook}, github: {}, mcp: {enabled: false}, discord: {enabled: false}}\n");
    assert_eq!(names(&cfg), ["hooks", "github"]);
    assert_eq!(cfg.blocks()[0].kind, "webhook");

    let cfg = Case::new("blocks: {muse: {}, old: {use: muse}, github: null}\n").load();
    assert_eq!(names(&cfg), ["mcp", "webhook", "github"]);
    assert_eq!(cfg.problems.len(), 2);
}

#[test]
fn version_one_files() {
    let cfg = Case::new("public_url: https://a.example.com\n").load();
    assert_eq!(names(&cfg)[0], "mcp", "a file without origins keeps the MCP block");
    let cfg = Case::new("origins: {slack: {}}\ndestinations: {github: {daily_cap: 3}}\n").load();
    assert!(!names(&cfg).contains(&"mcp".to_string()));
    assert_eq!(cfg.root["blocks"]["slack"]["engine"], false);
    assert_eq!(cfg.root["blocks"]["github"]["daily_cap"], 3);
}

#[test]
fn data_directories() {
    let case = Case::new("").var("CRABWIRE_DEFAULT_DATA_DIR", "/c").var("HOME", "/home/me");
    let root = case.dir.path().to_path_buf();
    assert_eq!(case.load().data_dir(), Path::new("/c"));
    let case = case.var("CRABWIRE_DATA", "b");
    assert_eq!(case.load().data_dir(), root.join("b"));
    let case = case.var("CRABWIRE_DATA_DIR", "~/a");
    assert_eq!(case.load().data_dir(), Path::new("/home/me/a"));
    assert_eq!(case.file("config/crabwire.yaml", "data_dir: own\n").load().data_dir(), root.join("own"));

    let case = Case::new("");
    let home = tempfile::tempdir().unwrap();
    let old = home.path().join(".local/share/switchboard");
    let case = case.var("HOME", home.path().to_str().unwrap());
    let data = case.dir.path().join("data");
    assert_eq!(case.load().data_dir(), data);
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join(DATABASE), "").unwrap();
    assert_eq!(case.load().data_dir(), old);
    let named = Options { dir: Some(case.dir.path().into()), ..Default::default() };
    assert_eq!(case.with(named).unwrap().data_dir(), data, "--dir never looks in the home directory");
    fs::create_dir(&data).unwrap();
    assert_eq!(case.load().data_dir(), data);
}

#[test]
fn hosted_platforms() {
    let case =
        |platform: &str| Case::new("").var("CRABWIRE_DEPLOY_PLATFORM", platform).var("CRABWIRE_DATA_DIR", "/data");
    assert_eq!(case("fly").var("FLY_APP_NAME", "hub").load().public_url().unwrap(), "https://hub.fly.dev");
    let render = case("render").var("RENDER_EXTERNAL_URL", "https://hub.onrender.com");
    assert_eq!(render.load().public_url().unwrap(), "https://hub.onrender.com");
    let railway = case("railway").var("RAILWAY_PUBLIC_DOMAIN", "hub.up.railway.app");
    assert_eq!(railway.load().public_url().unwrap(), "https://hub.up.railway.app");
    assert_eq!(
        railway.var("CRABWIRE_PUBLIC_URL", "https://own.example.com").load().public_url().unwrap(),
        "https://own.example.com"
    );
    for platform in ["fly", "koyeb", "compose"] {
        assert!(case(platform).fail().contains("CRABWIRE_PUBLIC_URL"));
    }
    let no_data = Case::new("").var("CRABWIRE_DEPLOY_PLATFORM", "fly").var("FLY_APP_NAME", "hub");
    assert!(no_data.fail().contains("CRABWIRE_DATA_DIR"));
}

#[test]
fn saved_block_settings_merge_under_the_file() {
    let app = App::for_tests(test_config(json!({"blocks": {"github": {"daily_cap": 5}}})));
    let mut events = app.bus.subscribe();
    save_block(&app, "github", json!({"daily_cap": 9, "repos": {"a": 1, "b": 2}})).unwrap();
    save_block(&app, "github", json!({"repos": {"b": null}})).unwrap();
    save_block(&app, "github", json!({"daily_cap": 9})).unwrap();
    save_block(&app, "slack", json!({})).unwrap();
    let mut reloads = 0;
    while let Ok(event) = events.try_recv() {
        reloads += matches!(event, Event::Reload) as u32;
    }
    assert_eq!(reloads, 3, "saving the same settings again changes nothing");
    assert_eq!(save_block(&app, "strange", json!({})).unwrap_err().status, 400);

    let load = |yaml| Case::new(yaml).load().with_stored_blocks(&app.store).unwrap();
    let cfg = load("blocks: {github: {daily_cap: 5}}\n");
    assert_eq!(cfg.root["blocks"]["github"], json!({"daily_cap": 5, "repos": {"a": 1}}));
    assert_eq!(names(&cfg), ["mcp", "webhook", "github", "slack"]);
    assert_eq!(names(&load("blocks: {slack: {enabled: false}}\n")), ["mcp", "webhook", "github"], "the file wins");

    app.store.kv_set(STORED, "gone", "{}").unwrap();
    let cfg = load("");
    assert_eq!(cfg.problems.len(), 1, "settings of an unknown block do not stop the server");
}

#[test]
fn block_settings_saved_at_once_all_survive() {
    let app = App::for_tests(test_config(json!({})));
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|s| {
        for n in 0..8 {
            let (app, start) = (&app, &start);
            s.spawn(move || {
                start.wait();
                for m in 0..20 {
                    let repo = format!("repo{n}-{m}");
                    save_block(app, "github", json!({"repos": {repo: n}})).unwrap();
                }
            });
        }
    });
    let saved: Value = serde_json::from_str(&app.store.kv_get(STORED, "github").unwrap().unwrap()).unwrap();
    assert_eq!(saved["repos"].as_object().unwrap().len(), 160);
}

#[test]
fn a_configuration_knows_the_settings_it_was_built_with() {
    let app = App::for_tests(test_config(json!({})));
    save_block(&app, "github", json!({"daily_cap": 9})).unwrap();
    save_block(&app, "slack", json!({})).unwrap();
    let cfg = Case::new("blocks: {github: {daily_cap: 5}}\n").load().with_stored_blocks(&app.store).unwrap();
    save_block(&app, "github", json!({"daily_cap": 10})).unwrap();
    assert_eq!(cfg.stored[0], ("github".into(), json!({"daily_cap": 9}).to_string()));
    assert_ne!(cfg.stored, stored_blocks(&app.store).unwrap(), "so the later change is noticed");
    assert_eq!(cfg.stored_only, ["slack"]);
}

#[test]
fn days_use_the_instance_time_zone() {
    let cfg = Case::new("timezone: Pacific/Auckland\n").load();
    assert_eq!(cfg.day(1_798_110_000.0), "2026-12-25");
    assert_eq!(Case::new("").load().day(1_798_110_000.0), "2026-12-24");
}
