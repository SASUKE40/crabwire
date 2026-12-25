//! Console API: chat and code platforms, paired computers and bot identities (docs/spec/21-console-api.md section 11).
//! A block that has more to offer serves further paths itself; a fixed path wins over the general one here.

use super::system::kit::{Answer, Body, Failure, Params, bytes};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Block,
    companion_server,
    core::avatars,
    http::{guard, login::Owner},
    types::Caller,
    util,
};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    response::Response,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const PLATFORMS: [&str; 9] =
    ["slack", "discord", "telegram", "lark", "matrix", "wechat", "imessage", "github", "webhook"];
const STATES: [&str; 4] = ["not_configured", "connected", "disconnected", "in_use_elsewhere"];

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/connections/{platform}", get(connection))
        .route("/api/connections/{platform}/avatar", get(avatar))
        .route("/api/connections/lark/credentials", post(lark_credentials))
        .route("/api/companions", get(companions))
        .route("/api/companions/{id}/revoke", post(revoke_companion))
        .route("/api/bot-identities/{block}", get(identity).post(set_identity))
}

fn not_found() -> Failure {
    Failure::new(404, "not_found")
}

/// The block that stands for a platform: the first one configured.
fn block_of(app: &SharedApp, platform: &str) -> Option<Arc<dyn Block>> {
    let first = app.cfg.blocks().into_iter().find(|b| b.kind == platform)?;
    app.blocks().get(&first.name).cloned()
}

// ---- Connections ----

async fn connection(State(app): State<SharedApp>, owner: Owner, Path(platform): Path<String>) -> Answer {
    if !PLATFORMS.contains(&platform.as_str()) {
        return Err(not_found());
    }
    let Some(block) = block_of(&app, &platform) else {
        return Ok(Json(json!({"platform": platform, "block": null, "state": "not_configured", "details": null})));
    };
    let (state, details) = match block.call_tool(&app, &owner.caller(), "__connection", json!({})).await {
        Ok(own) => (own.structured["state"].clone(), own.structured["details"].clone()),
        Err(e) if e.status == 404 => {
            let health = block.health(&app, true);
            (state(&health).into(), details(&app, &platform, block.as_ref(), &health).await?)
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Json(json!({"platform": platform, "block": block.cfg().name, "state": state, "details": details})))
}

fn state(health: &Value) -> &'static str {
    let told = STATES.into_iter().find(|s| health["state"] == **s);
    told.unwrap_or(match (health["configured"] != false, health["online"] == true) {
        (false, _) => "not_configured",
        (true, true) => "connected",
        (true, false) => "disconnected",
    })
}

/// What the page of a platform shows. Texts a provider sent stay out.
async fn details(app: &SharedApp, platform: &str, block: &dyn Block, health: &Value) -> Result<Value> {
    Ok(match platform {
        "slack" => {
            let workspaces = health["workspaces"].as_object().into_iter().flatten();
            let row = |(name, w): (&String, &Value)| json!({"name": name, "intake": w["intake"].as_str().unwrap_or("none"), "connected": w["connected"] == true});
            json!({"workspaces": workspaces.map(row).collect::<Vec<_>>()})
        }
        "github" => json!({
            "repositories": health["bound_repositories"].as_u64().unwrap_or(0), "credential": health["credential"],
            "dropped": health["dropped"].as_u64().unwrap_or(0), "refused": health["refused"].as_u64().unwrap_or(0),
        }),
        "webhook" => webhooks(app, block).await?,
        _ => match health["setup"].clone() {
            Value::Object(mut setup) => {
                setup.shift_remove("transport_health");
                setup.into()
            }
            _ => Value::Null,
        },
    })
}

async fn webhooks(app: &SharedApp, block: &dyn Block) -> Result<Value> {
    const COMMON: [&str; 8] = ["id", "name", "verify", "events", "refused", "last_event_at", "secret", "direction"];
    let tools = block.manifest().tools;
    let Some(tool) = tools.iter().find(|t| t.ends_with("_list")) else { return Ok(json!({"webhooks": []})) };
    let who = Caller { owner: true, ..Caller::system("console") };
    let listed = block.call_tool(app, &who, tool, json!({})).await?.structured;
    let row = |hook: &Value| -> Map<String, Value> {
        let own: &[&str] = if hook["direction"] == "in" { &["to", "url"] } else { &["address"] };
        COMMON.iter().chain(own).map(|key| (key.to_string(), hook[*key].clone())).collect()
    };
    let rows: Vec<_> = listed["webhooks"].as_array().into_iter().flatten().map(row).collect();
    Ok(json!({"webhooks": rows}))
}

async fn avatar(State(app): State<SharedApp>, owner: Owner, Path(platform): Path<String>) -> Result<Response, Failure> {
    let block = PLATFORMS.contains(&platform.as_str()).then(|| block_of(&app, &platform)).flatten();
    let found = block.ok_or_else(not_found)?.call_tool(&app, &owner.caller(), "__avatar", json!({})).await;
    let found = found.map_err(|e| {
        tracing::debug!(platform, "no picture to show: {e}");
        not_found()
    })?;
    let media = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    let media = media.into_iter().find(|m| found.structured["media_type"] == **m).ok_or_else(not_found)?;
    let picture = found.structured["data"].as_str().and_then(util::b64_decode).ok_or_else(not_found)?;
    Ok(avatars::picture(media, picture, true))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LarkCredentials {
    app_id: String,
    app_secret: String,
    verification_token: String,
    encrypt_key: String,
}

async fn lark_credentials(
    State(app): State<SharedApp>,
    _owner: Owner,
    q: Params,
    Body(new): Body<LarkCredentials>,
) -> Answer {
    let fields = [&new.app_id, &new.app_secret, &new.verification_token, &new.encrypt_key];
    if fields.iter().any(|f| f.chars().count() > 512) {
        return Err(Failure::invalid());
    }
    let block = match q.text("block") {
        Some(name) => app.blocks().get(name).filter(|b| b.cfg().kind == "lark").cloned(),
        None => block_of(&app, "lark"),
    };
    let block = block.ok_or_else(not_found)?;
    block.call_tool(&app, &Caller::system("console"), "__save_credentials", json!(new)).await?;
    Ok(Json(json!({"ok": true})))
}

// ---- Companions ----

async fn companions(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    Ok(Json(json!({"companions": companion_server::overview(&app)?})))
}

async fn revoke_companion(State(app): State<SharedApp>, owner: Owner, Path(id): Path<String>) -> Answer {
    Ok(Json(json!({"ok": companion_server::revoke(&app, &owner.caller(), &id)?})))
}

// ---- Bot identities ----

fn unavailable() -> Failure {
    Failure::new(404, "identity_unavailable")
}

/// Runs one of the block's identity tools. Codes the console knows pass; everything else means nothing was saved.
async fn ask(app: &SharedApp, owner: &Owner, block: &str, tool: &str, args: Value) -> Answer {
    let block = app.blocks().get(block).ok_or_else(unavailable)?;
    let answer = block.call_tool(app, &owner.caller(), tool, args).await;
    answer.map(|out| Json(out.structured)).map_err(|e: Error| match (e.status, e.code) {
        (500, _) => e.into(),
        (400, "invalid_identity" | "invalid_icon") => Failure::new(400, e.code).detail(e.message),
        (400, _) => Failure::new(400, "invalid_identity").detail(e.message),
        (403, _) => Failure::new(403, "missing_permission"),
        (404, _) => unavailable(),
        _ => {
            tracing::warn!(code = e.code, "bot identity not saved");
            Failure::new(502, "identity_not_saved")
        }
    })
}

async fn identity(State(app): State<SharedApp>, owner: Owner, Path(block): Path<String>) -> Answer {
    ask(&app, &owner, &block, "__identity", json!({})).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    space: Option<String>,
    name: Option<String>,
    icon: Option<String>,
    #[serde(default)]
    reset: bool,
    post_every_agent: Option<bool>,
}

async fn set_identity(
    State(app): State<SharedApp>,
    owner: Owner,
    Path(block): Path<String>,
    req: Request,
) -> Result<Response, Failure> {
    let invalid = |why: &str| Failure::new(400, "invalid_identity").detail(why);
    let body = bytes(req, &app).await?;
    let change: Change =
        serde_json::from_slice(&body).map_err(|_| invalid("Send a JSON object with name, icon or reset."))?;
    let changes = change.name.is_some() || change.icon.is_some() || change.post_every_agent.is_some();
    if change.reset == changes {
        return Err(invalid("Send either reset or at least one change."));
    }
    if change.post_every_agent.is_some() && change.space.is_none() {
        return Err(invalid("post_every_agent needs a space."));
    }
    let icon = match change.icon {
        Some(text) => Some(converted(text).await?),
        None => None,
    };
    let mut args = Map::new();
    let mut put = |key: &str, value: Option<Value>| value.map(|v| args.insert(key.into(), v));
    put("space", change.space.map(Value::from));
    put("name", change.name.map(Value::from));
    put("icon", icon.map(Value::from));
    put("post_every_agent", change.post_every_agent.map(Value::from));
    put("reset", change.reset.then(|| true.into()));
    let Json(saved) = ask(&app, &owner, &block, "__identity_set", args.into()).await?;
    Ok(guard::reply(200, saved))
}

/// The uploaded picture as the PNG that blocks take, both in base64.
async fn converted(icon: String) -> Result<String, Failure> {
    let done = tokio::task::spawn_blocking(move || {
        let bytes = util::b64_decode(&icon);
        let bytes = bytes.ok_or_else(|| Error::new(400, "invalid_icon", "The picture is not valid base64."))?;
        avatars::icon(&bytes).map(util::b64)
    });
    let done = done.await.map_err(|e| Error::internal(format!("icon task: {e}")))?;
    done.map_err(|e| if e.status == 400 { Failure::new(400, e.code).detail(e.message) } else { e.into() })
}

#[cfg(test)]
mod tests {
    use super::{
        super::system::testing::{Console, error},
        *,
    };
    use crate::{
        app::App,
        blocks::Manifest,
        config::{BlockCfg, test_config},
        types::ToolOutput,
    };
    use std::{collections::BTreeMap, sync::Mutex};

    /// A block with the hidden tools of a chat platform.
    struct Chat {
        cfg: BlockCfg,
        health: Value,
        answers: BTreeMap<&'static str, Result<Value>>,
        seen: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl Block for Chat {
        fn cfg(&self) -> &BlockCfg {
            &self.cfg
        }
        fn manifest(&self) -> Manifest {
            Manifest { id: self.cfg.kind.clone(), kind: "both", ..Default::default() }
        }
        fn health(&self, _: &SharedApp, _: bool) -> Value {
            self.health.clone()
        }
        async fn call_tool(&self, _: &SharedApp, _: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
            self.seen.lock().unwrap().push((tool.into(), args));
            let answer = self.answers.get(tool).cloned();
            answer.unwrap_or_else(|| Err(Error::not_found("Unknown tool"))).map(Into::into)
        }
    }

    fn with(kind: &str, health: Value, answers: Vec<(&'static str, Result<Value>)>) -> (SharedApp, Arc<Chat>) {
        let cfg = test_config(json!({"blocks": {"chat": {"use": kind}}}));
        let block = BlockCfg { name: "chat".into(), kind: kind.into(), raw: json!({}) };
        let chat =
            Arc::new(Chat { cfg: block, health, answers: answers.into_iter().collect(), seen: Mutex::default() });
        (App::with_only(cfg, BTreeMap::from([("chat".to_string(), chat.clone() as Arc<dyn Block>)])), chat)
    }

    async fn show(kind: &str, health: Value) -> Value {
        let (app, _) = with(kind, health, vec![]);
        let (status, body) = Console::new(&app).await.get(&format!("/connections/{kind}")).await;
        assert_eq!((status, &body["platform"], &body["block"]), (200, &json!(kind), &json!("chat")));
        body
    }

    #[tokio::test]
    async fn platforms_without_a_block() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        let none = json!({"platform": "matrix", "block": null, "state": "not_configured", "details": null});
        assert_eq!(console.get("/connections/matrix").await, (200, none));
        assert_eq!(console.get("/connections/fax").await, (404, error("not_found")));
        assert_eq!(console.get("/connections/matrix/avatar").await, (404, error("not_found")));
        assert_eq!(console.get("/connections/webhook").await.1["details"], json!({"webhooks": []}));
        let lark = json!({"app_id": "a", "app_secret": "b", "verification_token": "c", "encrypt_key": "d"});
        assert_eq!(console.call("POST", "/connections/lark/credentials", lark).await, (404, error("not_found")));
    }

    #[tokio::test]
    async fn details_by_platform() {
        let slack = json!({"online": true, "configured": true, "workspaces": {
            "acme": {"intake": "socket", "connected": true, "errors": ["xoxb-secret"]}}});
        let body = show("slack", slack).await;
        assert_eq!(body["state"], "connected");
        assert_eq!(body["details"], json!({"workspaces": [{"name": "acme", "intake": "socket", "connected": true}]}));
        let github = json!({"online": true, "state": "not_configured", "bound_repositories": 2, "credential": "app",
            "dropped": 1, "refused": 0, "credential_problem": "secret text"});
        let body = show("github", github).await;
        assert_eq!(body["state"], "not_configured");
        assert_eq!(body["details"], json!({"repositories": 2, "credential": "app", "dropped": 1, "refused": 0}));
        let matrix = json!({"online": false, "configured": true,
            "setup": {"homeserver": "https://m.example", "bot_user_id": null, "transport_health": {"error": "secret"}}});
        let body = show("matrix", matrix).await;
        assert_eq!(body["state"], "disconnected");
        assert_eq!(body["details"], json!({"homeserver": "https://m.example", "bot_user_id": null}));
    }

    #[tokio::test]
    async fn webhook_rows_hide_outbound_urls() {
        let app = App::for_tests(test_config(json!({})));
        let who = Caller { owner: true, ..Caller::system("console") };
        let block = app.block("webhook").unwrap();
        let inbound = json!({"name": "ci", "verify": "bearer", "to": "agent:codex"});
        block.call_tool(&app, &who, "webhook_create", inbound).await.unwrap();
        let (status, body) = Console::new(&app).await.get("/connections/webhook").await;
        assert_eq!((status, &body["state"]), (200, &json!("connected")));
        let row = body["details"]["webhooks"][0].as_object().unwrap();
        let keys: Vec<&str> = row.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["id", "name", "verify", "events", "refused", "last_event_at", "secret", "direction", "to", "url"]
        );
    }

    #[tokio::test]
    async fn a_block_can_describe_itself() {
        let own = json!({"state": "disconnected", "details": {"bot_name": "Crab"}});
        let picture = json!({"media_type": "image/png", "data": util::b64(b"png")});
        let (app, _) = with("discord", json!({}), vec![("__connection", Ok(own)), ("__avatar", Ok(picture))]);
        let console = Console::new(&app).await;
        let (_, body) = console.get("/connections/discord").await;
        assert_eq!((&body["state"], &body["details"]["bot_name"]), (&json!("disconnected"), &json!("Crab")));
        let got = console.send(console.request("GET", "/connections/discord/avatar").body(Default::default()).unwrap());
        let got = got.await;
        assert_eq!(
            (got.status, got.text.as_str(), &got.headers["content-type"]),
            (200, "png", &"image/png".parse().unwrap())
        );
        assert!(got.headers["cache-control"].to_str().unwrap().contains("no-store"));
        let html = json!({"media_type": "text/html", "data": util::b64(b"<b>")});
        let (app, _) = with("discord", json!({}), vec![("__avatar", Ok(html))]);
        assert_eq!(Console::new(&app).await.get("/connections/discord/avatar").await.0, 404);
    }

    #[tokio::test]
    async fn lark_credentials_reach_the_block() {
        let (app, chat) = with("lark", json!({}), vec![("__save_credentials", Ok(json!({"ok": true})))]);
        let console = Console::new(&app).await;
        let body = json!({"app_id": "a", "app_secret": "b", "verification_token": "c", "encrypt_key": "d"});
        let path = "/connections/lark/credentials";
        assert_eq!(console.call("POST", path, body.clone()).await, (200, json!({"ok": true})));
        assert_eq!(console.call("POST", &format!("{path}?block=chat"), body.clone()).await.0, 200);
        assert_eq!(console.call("POST", &format!("{path}?block=x"), body.clone()).await, (404, error("not_found")));
        assert_eq!(chat.seen.lock().unwrap()[0], ("__save_credentials".to_string(), body.clone()));
        let mut long = body.clone();
        long["app_id"] = "a".repeat(513).into();
        for bad in [long, json!({"app_id": "a"})] {
            assert_eq!(console.call("POST", path, bad).await, (400, error("invalid_request")));
        }
        let refused = Err(Error::new(503, "unavailable", "x"));
        let (app, _) = with("lark", json!({}), vec![("__save_credentials", refused)]);
        assert_eq!(Console::new(&app).await.call("POST", path, body).await, (503, error("unavailable")));
    }

    #[tokio::test]
    async fn companions() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        assert_eq!(console.get("/companions").await, (200, json!({"companions": []})));
        assert_eq!(console.call("POST", "/companions/none/revoke", Value::Null).await, (200, json!({"ok": false})));
    }

    #[tokio::test]
    async fn identities() {
        let saved = json!({"block": "chat", "platform": "discord", "identity": {}, "spaces": []});
        let (app, chat) =
            with("discord", json!({}), vec![("__identity", Ok(saved.clone())), ("__identity_set", Ok(saved.clone()))]);
        let console = Console::new(&app).await;
        let path = "/bot-identities/chat";
        assert_eq!(console.get(path).await, (200, saved.clone()));
        assert_eq!(console.get("/bot-identities/none").await, (404, error("identity_unavailable")));

        let mut jpeg = std::io::Cursor::new(vec![]);
        image::RgbImage::new(40, 20).write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let change = json!({"space": "main", "name": "Crab", "icon": util::b64(jpeg.into_inner())});
        assert_eq!(console.call("POST", path, change).await, (200, saved));
        let sent = chat.seen.lock().unwrap().last().unwrap().1.clone();
        assert_eq!((&sent["space"], &sent["name"], sent.get("reset")), (&json!("main"), &json!("Crab"), None));
        assert!(util::b64_decode(sent["icon"].as_str().unwrap()).unwrap().starts_with(b"\x89PNG"));

        for (bad, code) in [
            (json!({}), "invalid_identity"),
            (json!({"reset": true, "name": "x"}), "invalid_identity"),
            (json!({"post_every_agent": true}), "invalid_identity"),
            (json!({"name": 1}), "invalid_identity"),
            (json!({"title": "x"}), "invalid_identity"),
            (json!({"icon": "%"}), "invalid_icon"),
            (json!({"icon": util::b64(b"GIF89a")}), "invalid_icon"),
        ] {
            let (status, body) = console.call("POST", path, bad).await;
            assert_eq!((status, &body["error"]), (400, &json!(code)));
        }
    }

    #[tokio::test]
    async fn identity_errors_hide_the_provider() {
        for (e, status, code) in [
            (Error::new(403, "missing_permission", "x"), 403, "missing_permission"),
            (Error::new(404, "identity_unavailable", "x"), 404, "identity_unavailable"),
            (Error::upstream("token hunter2"), 502, "identity_not_saved"),
        ] {
            let (app, _) = with("discord", json!({}), vec![("__identity_set", Err(e))]);
            let got = Console::new(&app).await.call("POST", "/bot-identities/chat", json!({"reset": true})).await;
            assert_eq!(got, (status, error(code)));
        }
    }
}
