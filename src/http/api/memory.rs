//! Console API: memory with its archive and its copies elsewhere (docs/spec/21-console-api.md section 8).

use super::system::kit::{Answer, Body, Failure, Params, bytes, essence};
use crate::{
    Error,
    app::SharedApp,
    core::memory::{self, ConsoleQuery, EntryRef, cloud},
    http::login::{Client, Owner},
};
use axum::{
    Json, Router,
    extract::{FromRequest, Multipart, Path, Request, State},
    http::header,
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

const MAX_QUERY: usize = 500;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/memory", get(read))
        .route("/api/memory/settings", get(settings).post(set_settings))
        .route("/api/memory/export", get(export))
        .route("/api/memory/import", post(import))
        .route("/api/memory/backup", get(backup).post(configure_backup))
        .route("/api/memory/backup/now", post(back_up))
        .route("/api/memory/backup/restore", post(restore_backup))
        .route("/api/memory/cloud", get(cloud))
        .route("/api/memory/cloud/callback", get(cloud_callback))
        .route("/api/memory/cloud/{service}/connect", post(cloud_connect))
        .route("/api/memory/cloud/{service}/copy", post(cloud_copy))
        .route("/api/memory/cloud/{service}/disconnect", post(cloud_disconnect))
        .route("/api/memory/{id}", delete(remove))
        .route("/api/memory/{id}/{verb}", post(change))
}

// ---- Reading ----

async fn read(State(app): State<SharedApp>, owner: Owner, q: Params) -> Answer {
    let who = owner.caller();
    let own = |name: &str| q.text(name).map(str::to_string);
    if q.0.find("id").is_some() || q.0.find("key").is_some() {
        let target = EntryRef {
            id: own("id"),
            scope: own("scope"),
            namespace: own("namespace"),
            key: own("key"),
            ..EntryRef::default()
        };
        return Ok(Json(memory::console_entry(&app, &who, &target).map_err(unreadable)?));
    }
    let query = ConsoleQuery {
        scope: own("scope"),
        namespace: own("namespace"),
        limit: q.int("limit", 1..=200)?.unwrap_or(50),
        offset: q.int("offset", 0..=i64::MAX - 200)?.unwrap_or(0),
        q: q.short("q", MAX_QUERY).map_err(|_| Failure::param("search query"))?.map(str::to_string),
    };
    Ok(Json(memory::console_list(&app, &who, &query).map_err(unreadable)?))
}

/// Reads answer with the short text itself.
fn unreadable(e: Error) -> Failure {
    if e.message.starts_with("query is empty") {
        return Failure::new(400, "query has no searchable words");
    }
    Failure::sentence(e)
}

// ---- Changing entries ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    title: String,
    body: String,
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    to_scope: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    rev: i64,
}

async fn parsed<T: DeserializeOwned>(req: Request, app: &SharedApp) -> Result<T, Failure> {
    Body::from_request(req, app).await.map(|Body(body)| body)
}

async fn change(
    State(app): State<SharedApp>,
    owner: Owner,
    Path((id, verb)): Path<(String, String)>,
    req: Request,
) -> Answer {
    let who = owner.caller();
    let done = match verb.as_str() {
        "edit" => {
            let new: Edit = parsed(req, &app).await?;
            memory::edit(&app, &who, &id, &new.title, &new.body, new.tags.as_deref())
        }
        "move" => memory::move_to(&app, &who, &id, &parsed::<Move>(req, &app).await?.to_scope),
        "promote" => memory::promote(&app, &who, &id),
        "rename" => memory::rename(&app, &who, &id, &parsed::<Rename>(req, &app).await?.path),
        "restore" => memory::restore(&app, &who, &EntryRef::id(&id), parsed::<Restore>(req, &app).await?.rev),
        _ => return Err(Failure::new(404, "not_found")),
    };
    done.map(Json).map_err(unchanged)
}

async fn remove(State(app): State<SharedApp>, owner: Owner, Path(id): Path<String>) -> Answer {
    memory::delete(&app, &owner.caller(), &EntryRef::id(&id)).map(Json).map_err(unchanged)
}

fn unchanged(e: Error) -> Failure {
    match e.status {
        500 => e.into(),
        404 => Failure::new(404, "memory_not_found"),
        _ => Failure::new(400, "memory_not_changed").detail(e.message.trim_start_matches("Error: ")),
    }
}

// ---- Settings ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    sync: bool,
}

async fn settings(State(app): State<SharedApp>, owner: Owner) -> Answer {
    Ok(Json(memory::settings(&app, &owner.caller(), None)?))
}

async fn set_settings(State(app): State<SharedApp>, owner: Owner, Body(new): Body<Settings>) -> Answer {
    Ok(Json(memory::settings(&app, &owner.caller(), Some(new.sync))?))
}

// ---- Archive ----

async fn export(State(app): State<SharedApp>, owner: Owner) -> Result<Response, Failure> {
    let (name, archive) = memory::export(&app, &owner.caller()).await.map_err(Failure::sentence)?;
    let headers = [
        (header::CONTENT_TYPE, "application/zip".to_string()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"crabwire-memory-{name}\"")),
        (header::CACHE_CONTROL, "no-store".to_string()),
    ];
    Ok((headers, archive).into_response())
}

async fn import(State(app): State<SharedApp>, owner: Owner, q: Params, req: Request) -> Answer {
    let (trust_owner, overwrite) = (q.switch("trust_owner")?, q.switch("overwrite")?);
    let archive = uploaded(req, &app).await?;
    if archive.len() > memory::MAX_ARCHIVE {
        return Err(Failure::new(413, "request_too_large"));
    }
    let counts = memory::import(&app, &owner.caller(), archive, trust_owner, overwrite).await;
    counts.map(Json).map_err(Failure::sentence)
}

/// The archive: the field `file` of a form, or the whole body.
async fn uploaded(req: Request, app: &SharedApp) -> Result<Vec<u8>, Failure> {
    let kind = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !essence(kind).eq_ignore_ascii_case("multipart/form-data") {
        return Ok(bytes(req, app).await?.into());
    }
    let unreadable = |status: axum::http::StatusCode| match status.as_u16() {
        413 => Failure::new(413, "request_too_large"),
        _ => Failure::new(400, "The upload could not be read. Choose the archive again."),
    };
    let mut form = Multipart::from_request(req, app).await.map_err(|e| unreadable(e.status()))?;
    while let Some(field) = form.next_field().await.map_err(|e| unreadable(e.status()))? {
        if field.name() == Some("file") {
            return Ok(field.bytes().await.map_err(|e| unreadable(e.status()))?.into());
        }
    }
    Err(Failure::new(400, "Choose a memory archive to import."))
}

// ---- Git backup ----

async fn backup(State(app): State<SharedApp>, owner: Owner) -> Answer {
    memory::backup_status(&app, &owner.caller()).map(Json).map_err(Failure::sentence)
}

async fn configure_backup(
    State(app): State<SharedApp>,
    owner: Owner,
    Body(new): Body<memory::BackupSettings>,
) -> Answer {
    memory::backup_configure(&app, &owner.caller(), new).map(Json).map_err(Failure::sentence)
}

async fn back_up(State(app): State<SharedApp>, owner: Owner) -> Answer {
    memory::backup_now(&app, &owner.caller()).await.map(Json).map_err(Failure::sentence)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RestoreFrom {
    #[serde(rename = "ref")]
    ref_: Option<String>,
    trust_owner: bool,
    overwrite: bool,
}

async fn restore_backup(State(app): State<SharedApp>, owner: Owner, req: Request) -> Answer<Value> {
    let from: RestoreFrom = if req.headers().contains_key(header::CONTENT_TYPE) {
        parsed(req, &app).await?
    } else if bytes(req, &app).await?.is_empty() {
        RestoreFrom::default()
    } else {
        return Err(Failure::invalid());
    };
    let RestoreFrom { ref_, trust_owner, overwrite } = from;
    let args = memory::RestoreArgs { ref_, trust_owner, overwrite };
    memory::backup_restore(&app, &owner.caller(), args).await.map(Json).map_err(Failure::sentence)
}

// ---- Copies in Notion and Google Drive ----

async fn cloud(State(app): State<SharedApp>, owner: Owner, at: Client) -> Answer {
    cloud::status(&app, &owner.caller(), at.base.as_deref()).map(Json).map_err(Failure::sentence)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CloudClient {
    client_id: String,
    client_secret: String,
}

async fn cloud_connect(
    State(app): State<SharedApp>,
    owner: Owner,
    at: Client,
    Path(service): Path<String>,
    Body(given): Body<CloudClient>,
) -> Answer {
    let service = cloud::Service::parse(&service).map_err(Failure::sentence)?;
    let base = at.base.ok_or_else(|| Failure::new(400, "This server has no public address yet."))?;
    let CloudClient { client_id, client_secret } = given;
    let trim = |s: String| s.trim().to_string();
    let client = (!client_id.trim().is_empty())
        .then(|| cloud::Client { id: trim(client_id), secret: Some(trim(client_secret)) });
    let url = cloud::begin(&app, &owner.caller(), service, &base, client).await.map_err(Failure::sentence)?;
    Ok(Json(json!({"url": url})))
}

/// Notion and Google send the owner's browser here.
async fn cloud_callback(State(app): State<SharedApp>, owner: Owner, q: Params) -> Response {
    let text = |name: &str| q.text(name).unwrap_or_default();
    let code = Some(text("code")).filter(|code| !code.is_empty());
    let done = cloud::finish(&app, &owner.caller(), text("state"), code).await;
    let result = match done {
        Ok(service) => service.id(),
        Err(e) => {
            tracing::warn!("memory copy sign-in: {}", e.message);
            "refused"
        }
    };
    let headers = [(header::CACHE_CONTROL, "no-store"), (header::REFERRER_POLICY, "no-referrer")];
    (headers, Redirect::to(&format!("/memory?view=backup&cloud={result}"))).into_response()
}

async fn cloud_copy(State(app): State<SharedApp>, owner: Owner, Path(service): Path<String>) -> Answer {
    let service = cloud::Service::parse(&service).map_err(Failure::sentence)?;
    cloud::copy_now(&app, &owner.caller(), service).map_err(Failure::sentence)?;
    Ok(Json(json!({"started": true})))
}

async fn cloud_disconnect(State(app): State<SharedApp>, owner: Owner, Path(service): Path<String>) -> Answer {
    let service = cloud::Service::parse(&service).map_err(Failure::sentence)?;
    cloud::disconnect(&app, &owner.caller(), service).map_err(Failure::sentence)?;
    Ok(Json(json!({"connected": false})))
}

#[cfg(test)]
mod tests {
    use super::{
        super::system::testing::{Console, Got, error},
        *,
    };
    use crate::{app::App, config::test_config, types::Caller};
    use serde_json::json;

    async fn console() -> (SharedApp, Console, String) {
        let app = App::for_tests(test_config(json!({})));
        let args = json!({"scope": "agent:codex", "namespace": "notes", "title": "Tabs", "body": "Use tabs.\nAlways."});
        let who = Caller { owner: true, ..Caller::system("codex") };
        let made = crate::core::call(&app, &who, "memory_write", args).await.unwrap().structured;
        let id = made["id"].as_str().unwrap().to_string();
        let console = Console::new(&app).await;
        (app, console, id)
    }

    #[tokio::test]
    async fn reading() {
        let (_app, console, id) = console().await;
        let (status, body) = console.get("/memory?limit=1").await;
        assert_eq!((status, &body["items"][0]["id"], &body["next_offset"]), (200, &json!(id), &Value::Null));
        assert!(body["items"][0].get("body").is_none() && body["items"][0]["summary"].is_string());
        assert_eq!(body["scopes"]["general"], json!({}));
        let (_, one) = console.get(&format!("/memory?id={id}")).await;
        assert_eq!(one["entry"]["body"], "Use tabs.\nAlways.");
        assert_eq!(one["entry"]["history"].as_array().unwrap().len(), 1);
        let (_, found) = console.get("/memory?q=tabs").await;
        assert!(found["items"][0]["snippet"].is_string() && found["next_offset"].is_null());

        let provide = "provide id or scope, namespace and key";
        for (query, status, code) in [
            ("id=", 400, provide),
            ("key=x", 400, provide),
            ("id=mem_none", 404, "memory not found"),
            (&format!("id={id}&scope=general"), 404, "memory not found"),
            ("scope=project:none", 404, "scope not found"),
            ("namespace=A%20b", 400, "invalid namespace"),
            ("limit=0", 400, "invalid limit"),
            ("limit=201", 400, "invalid limit"),
            ("offset=-1", 400, "invalid offset"),
            ("q=%3F%21", 400, "query has no searchable words"),
            ("q=%20", 400, "query has no searchable words"),
            (&format!("q={}", "a".repeat(501)), 400, "invalid search query"),
        ] {
            assert_eq!(console.get(&format!("/memory?{query}")).await, (status, error(code)), "{query}");
        }
    }

    #[tokio::test]
    async fn changing() {
        let (_app, console, id) = console().await;
        let at = |verb: &str| format!("/memory/{id}/{verb}");
        let (status, body) = console.call("POST", &at("edit"), json!({"title": "Spaces", "body": "No."})).await;
        assert_eq!((status, &body["id"], &body["title"]), (200, &json!(id), &json!("Spaces")));
        let (_, one) = console.get(&format!("/memory?id={id}")).await;
        let revs = one["entry"]["history"].as_array().unwrap();
        let first = revs.iter().map(|r| r["rev"].as_i64().unwrap()).min().unwrap();
        let (status, body) = console.call("POST", &at("restore"), json!({"rev": first})).await;
        assert_eq!((status, &body["id"], &body["restored"]), (200, &json!(id), &json!(first)));
        let (status, body) = console.call("POST", &at("promote"), Value::Null).await;
        assert_eq!((status, &body["to"]), (200, &json!("general")));
        let (status, body) = console.call("POST", &at("move"), json!({"to_scope": "agent:codex"})).await;
        assert_eq!((status, &body["moved"]), (200, &json!(id)));
        let path = one["entry"]["path"].as_str().unwrap();
        let renamed = path.rsplit_once('/').unwrap().0.to_string() + "/style.md";
        let (status, body) = console.call("POST", &at("rename"), json!({"path": renamed})).await;
        assert!(status == 200 && !body["renamed"].is_null() && body["message"].is_string(), "{body}");

        for (verb, body, status, code) in [
            ("edit", json!({"title": "x"}), 400, "invalid_request"),
            ("edit", json!({"title": "x", "body": "y", "mode": "append"}), 400, "invalid_request"),
            ("restore", json!({"rev": "1"}), 400, "invalid_request"),
            ("rename", Value::Null, 400, "invalid_request"),
            ("shred", json!({}), 404, "not_found"),
            ("restore", json!({"rev": 99_999}), 404, "memory_not_found"),
        ] {
            assert_eq!(console.call("POST", &at(verb), body).await, (status, error(code)), "{verb}");
        }
        let (status, body) = console.call("POST", &at("rename"), json!({"path": "/memories/general/a.md"})).await;
        assert_eq!((status, &body["error"]), (400, &json!("memory_not_changed")));
        assert!(!body["detail"].as_str().unwrap().starts_with("Error"));

        let path = format!("/memory/{id}");
        assert_eq!(console.call("DELETE", &path, Value::Null).await, (200, json!({"deleted": id})));
        assert_eq!(console.call("DELETE", &path, Value::Null).await, (404, error("memory_not_found")));
    }

    #[tokio::test]
    async fn sync_setting() {
        let (_app, console, _) = console().await;
        assert_eq!(
            console.call("POST", "/memory/settings", json!({"sync": false})).await,
            (200, json!({"sync": false}))
        );
        assert_eq!(console.get("/memory/settings").await, (200, json!({"sync": false})));
        assert_eq!(
            console.call("POST", "/memory/settings", json!({"sync": "true"})).await,
            (400, error("invalid_request"))
        );
    }

    async fn import_into(console: &Console, query: &str, kind: &str, body: Vec<u8>) -> Got {
        let request = console.request("POST", &format!("/memory/import{query}")).header("content-type", kind);
        console.send(request.body(body.into()).unwrap()).await
    }

    #[tokio::test]
    async fn an_archive_goes_out_and_in() {
        let (_app, console, id) = console().await;
        let got = console.send(console.request("GET", "/memory/export").body(Default::default()).unwrap()).await;
        let name = got.headers["content-disposition"].to_str().unwrap().to_string();
        assert!(name.starts_with("attachment; filename=\"crabwire-memory-2") && name.ends_with(".zip\""), "{name}");
        assert_eq!((got.status, &got.headers["content-type"]), (200, &"application/zip".parse().unwrap()));

        let app = App::for_tests(test_config(json!({})));
        let other = Console::new(&app).await;
        let first = import_into(&other, "?trust_owner=false", "application/zip", got.bytes.clone()).await;
        assert_eq!((first.status, &first.body["created"], &first.body["skipped"]), (200, &json!(1), &json!(0)));
        assert_eq!(other.get(&format!("/memory?id={id}")).await.0, 200);

        let mut form = b"--xx\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.zip\"\r\n\r\n".to_vec();
        form.extend(&got.bytes);
        form.extend(b"\r\n--xx--\r\n");
        let again = import_into(&other, "", "multipart/form-data; boundary=xx", form).await;
        assert_eq!((again.status, &again.body["created"], &again.body["unchanged"]), (200, &json!(0), &json!(1)));

        for (query, kind, body, code) in [
            ("?trust_owner=1", "application/zip", vec![], "invalid trust_owner"),
            ("?overwrite=True", "application/zip", vec![], "invalid overwrite"),
            ("", "multipart/form-data; boundary=xx", b"--xx--\r\n".to_vec(), "Choose a memory archive to import."),
        ] {
            let refused = import_into(&other, query, kind, body).await;
            assert_eq!((refused.status, refused.body), (400, error(code)));
        }
        let junk = import_into(&other, "", "application/zip", b"junk".to_vec()).await;
        assert!(junk.status == 400 && junk.body["error"].as_str().unwrap().contains(' '), "{}", junk.body);
        let large = import_into(&other, "", "application/zip", vec![0; memory::MAX_ARCHIVE + 1]).await;
        assert_eq!((large.status, large.body), (413, error("request_too_large")));
    }

    #[tokio::test]
    async fn git_backup() {
        let (_app, console, _) = console().await;
        let (status, body) = console.get("/memory/backup").await;
        assert_eq!((status, &body["enabled"], &body["credential_saved"]), (200, &json!(false), &json!(false)));
        let remote = "https://git.example.com/me/notes.git";
        let new = json!({"remote": remote, "credential": "hunter2-token", "claim": true});
        let (status, body) = console.call("POST", "/memory/backup", new).await;
        assert_eq!((status, &body["remote"], &body["credential_saved"]), (200, &json!(remote), &json!(true)));
        assert!(body["link"].as_str().unwrap().contains("/claim/") && body["link_expires_at"].is_string());
        assert!(!body.to_string().contains("hunter2"));

        let bad = json!({"remote": "https://me:hunter2@git.example.com/x"});
        let (status, body) = console.call("POST", "/memory/backup", bad).await;
        assert!(
            status == 400 && body["error"].as_str().unwrap().contains(' ') && !body.to_string().contains("hunter2")
        );
        for (path, body) in
            [("/memory/backup", json!({"url": "x"})), ("/memory/backup/restore", json!({"force": true}))]
        {
            assert_eq!(console.call("POST", path, body).await, (400, error("invalid_request")));
        }
        let (status, body) = console.call("POST", "/memory/backup/restore", json!({"ref": "../x"})).await;
        assert!(status == 400 && body["error"].as_str().unwrap().contains(' '), "{body}");
    }

    #[tokio::test]
    async fn backup_needs_a_remote() {
        let (_app, console, _) = console().await;
        for path in ["/memory/backup/now", "/memory/backup/restore"] {
            let (status, body) = console.call("POST", path, Value::Null).await;
            assert!(status >= 400 && body["error"].as_str().unwrap().contains(' '), "{body}");
        }
    }
}
