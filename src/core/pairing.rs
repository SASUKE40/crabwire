//! Pairing codes, paired keys, agent-initiated pairing and renames.

use crate::{
    Error, Result,
    app::SharedApp,
    blocks::{self, grok_routine},
    bus::Event,
    core::{
        access, agents, audit,
        claims::{self, Field, Kind, Then},
        conversations, files, inbox, memory, messaging, projects, routes, targets, visibility, wakes,
    },
    http::{
        guard::{self, escape},
        login::{Client, OwnerForm},
        oauth,
    },
    mcp::events,
    store::Store,
    types::*,
    util,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use regex::Regex;
use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pair_codes (
    code TEXT PRIMARY KEY, agent TEXT NOT NULL, project TEXT, client TEXT, created_by TEXT NOT NULL,
    expires_at REAL NOT NULL, used_at REAL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pair_keys (
    seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, token TEXT NOT NULL UNIQUE, agent TEXT NOT NULL,
    project TEXT, client TEXT, grants TEXT NOT NULL, created_by TEXT NOT NULL, created_at REAL NOT NULL,
    last_used_at REAL, revoked_at REAL
);
CREATE INDEX IF NOT EXISTS pair_keys_agent ON pair_keys(agent);
CREATE TABLE IF NOT EXISTS pair_requests (
    id TEXT PRIMARY KEY, token TEXT NOT NULL, agent TEXT NOT NULL, project TEXT, client TEXT,
    expires_at REAL NOT NULL, approved_at REAL, collected_at REAL
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["connect_code", "connect_list", "connect_revoke", "agent_rename"];

const CODE_LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LIFE: f64 = 600.0;
/// Life of a registration, and of the code it yields once approved.
const REQUEST_LIFE: f64 = 1800.0;
const MAX_CLIENT: usize = 120;
const PAIRING_FAILURE: &str = "pairing failure";
const PAIRING_REQUEST: &str = "pairing request";

#[derive(Debug, Clone, Default)]
pub struct PairedKey {
    pub id: String,
    pub agent: String,
    pub project: Option<String>,
    pub client: Option<String>,
    /// Memory scopes.
    pub grants: Vec<String>,
}

/// A key with its history, for lists.
#[derive(Debug, Clone, Default)]
pub struct KeyRecord {
    pub key: PairedKey,
    pub created_by: String,
    pub created_at: f64,
    pub last_used_at: Option<f64>,
    pub revoked_at: Option<f64>,
}

const KEY_COLUMNS: &str = "id, agent, project, client, grants, created_by, created_at, last_used_at, revoked_at";

fn key_record(r: &Row) -> rusqlite::Result<KeyRecord> {
    let grants: String = r.get(4)?;
    Ok(KeyRecord {
        key: PairedKey {
            id: r.get(0)?,
            agent: r.get(1)?,
            project: r.get(2)?,
            client: r.get(3)?,
            grants: serde_json::from_str(&grants).unwrap_or_default(),
        },
        created_by: r.get(5)?,
        created_at: r.get(6)?,
        last_used_at: r.get(7)?,
        revoked_at: r.get(8)?,
    })
}

/// What a code or a new key is for.
#[derive(Debug, Clone)]
struct Grantee {
    agent: String,
    project: Option<String>,
    client: Option<String>,
}

impl Grantee {
    fn new(app: &SharedApp, agent: &str, project: Option<&str>, client: Option<&str>) -> Result<Self> {
        let agent = agent.trim().to_lowercase();
        if !agents::valid_name(&agent) {
            return Err(Error::invalid(
                "Choose another agent name: 1 to 40 lowercase letters, digits and dashes, not a reserved word.",
            ));
        }
        let filled = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let client = filled(client);
        if client.as_ref().is_some_and(|c| c.chars().count() > MAX_CLIENT) {
            return Err(Error::invalid(format!("client can have at most {MAX_CLIENT} characters.")));
        }
        let project = filled(project).map(|p| projects::require(app, &p)).transpose()?;
        Ok(Self { agent, project, client })
    }
}

// ---- Keys ----

/// Active key for a `crabwire_...` token; updates its last-used time at most once a minute.
pub fn lookup(app: &SharedApp, token: &str) -> Result<Option<PairedKey>> {
    if !token.starts_with("crabwire_") {
        return Ok(None);
    }
    let now = util::now();
    app.store.with(|c| {
        let sql = format!("SELECT {KEY_COLUMNS} FROM pair_keys WHERE token=?1 AND revoked_at IS NULL");
        let Some(row) = c.query_row(&sql, [util::sha256_hex(token)], key_record).optional()? else { return Ok(None) };
        if row.last_used_at.is_none_or(|at| now - at > 60.0) {
            c.execute("UPDATE pair_keys SET last_used_at=?2 WHERE id=?1", params![row.key.id, now])?;
        }
        Ok(Some(row.key))
    })
}

/// The active key with this id.
pub(super) fn by_id(app: &SharedApp, id: &str) -> Result<Option<PairedKey>> {
    let sql = format!("SELECT {KEY_COLUMNS} FROM pair_keys WHERE id=?1 AND revoked_at IS NULL");
    app.store.with(|c| Ok(c.query_row(&sql, [id], key_record).optional()?.map(|row| row.key)))
}

/// Agents with at least one active key.
pub fn agents(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT DISTINCT agent FROM pair_keys WHERE revoked_at IS NULL ORDER BY agent")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Keys, newest first.
pub fn keys(app: &SharedApp, include_revoked: bool) -> Result<Vec<KeyRecord>> {
    app.store.with(|c| {
        let sql = format!("SELECT {KEY_COLUMNS} FROM pair_keys WHERE ?1 OR revoked_at IS NULL ORDER BY seq DESC");
        let mut q = c.prepare(&sql)?;
        let rows = q.query_map([include_revoked], key_record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Memory scopes of a new key: its own, and then everything (`*`, projects that come later included), unless the
/// configuration names scopes for the agent or the code is for one project.
fn grants(app: &SharedApp, to: &Grantee) -> Result<Vec<String>> {
    let path = format!("auth.key_scopes.{}", to.agent);
    let configured = app.cfg.strings(&path).or_else(|| Some(vec![app.cfg.str(&path)?.to_string()]));
    let all = || if to.project.is_none() { vec!["*".to_string()] } else { vec![] };
    let mut out = vec![format!("agent:{}", to.agent)];
    out.extend(configured.unwrap_or_else(all));
    out.extend(to.project.iter().map(|p| format!("project:{p}")));
    let mut seen = std::collections::HashSet::new();
    out.retain(|scope| seen.insert(scope.clone()));
    Ok(out)
}

/// Inserts a key and returns its id and token.
fn insert_key(tx: &Transaction, to: &Grantee, grants: &[String], by: &str) -> Result<(String, String)> {
    let id = format!("ak_{}", hex::encode(util::random_bytes::<6>()));
    let token = format!("crabwire_{}", util::token(32));
    tx.execute(
        "INSERT INTO pair_keys (id, token, agent, project, client, grants, created_by, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            id,
            util::sha256_hex(&token),
            to.agent,
            to.project,
            to.client,
            serde_json::to_string(grants)?,
            by,
            util::now()
        ],
    )?;
    Ok((id, token))
}

/// Creates a key directly (`deliver=true`, channel pairing). Returns the key id and the token.
pub fn issue(
    app: &SharedApp,
    agent: &str,
    project: Option<&str>,
    client: Option<&str>,
    by: &str,
) -> Result<(String, String)> {
    let to = Grantee::new(app, agent, project, client)?;
    let grants = grants(app, &to)?;
    let made = app.store.tx(|tx| {
        // A rename may have come in between.
        if let Some(project) = &to.project
            && !projects::exists(tx, project)?
        {
            return Err(Error::conflict(format!("The project {project} is no longer there. Try again.")));
        }
        insert_key(tx, &to, &grants, by)
    })?;
    app.bus.emit(Event::Changed { topic: "tokens" });
    Ok(made)
}

/// Takes one memory scope away from a key. Returns the scopes left and whether it had this one; `None` when there
/// is no such active key.
pub fn remove_grant(app: &SharedApp, who: &Caller, key_id: &str, scope: &str) -> Result<Option<(Vec<String>, bool)>> {
    let found = app.store.tx(|tx| {
        let sql = format!("SELECT {KEY_COLUMNS} FROM pair_keys WHERE id=?1 AND revoked_at IS NULL");
        let Some(row) = tx.query_row(&sql, [key_id], key_record).optional()? else { return Ok(None) };
        let left: Vec<String> = row.key.grants.iter().filter(|g| *g != scope).cloned().collect();
        let removed = left.len() < row.key.grants.len();
        tx.execute("UPDATE pair_keys SET grants=?2 WHERE id=?1", [key_id, &serde_json::to_string(&left)?])?;
        Ok(Some((row.key.agent, left, removed)))
    })?;
    let Some((agent, left, removed)) = found else { return Ok(None) };
    if removed {
        let entry = audit::Entry::by(who, "core", "memory_grant_removed").target(format!("{agent}/{key_id}"));
        audit::record(app, entry.outcome("ok", scope));
        app.bus.emit(Event::Access { agent });
    }
    Ok(Some((left, removed)))
}

// ---- Codes ----

fn normalise_code(text: &str) -> String {
    text.to_uppercase().chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Stores a new code and returns it as `XXXXX-XXXXX`.
fn insert_code(tx: &Transaction, to: &Grantee, by: &str, expires_at: f64) -> Result<String> {
    // 32 letters, so every random byte maps without bias.
    let letters = util::random_bytes::<10>().map(|b| char::from(CODE_LETTERS[usize::from(b % 32)]));
    let code: String = letters.iter().collect();
    tx.execute("DELETE FROM pair_codes WHERE expires_at<?1", [util::now() - 86_400.0])?;
    tx.execute(
        "INSERT INTO pair_codes VALUES (?1,?2,?3,?4,?5,?6,NULL)",
        params![util::sha256_hex(&code), to.agent, to.project, to.client, by, expires_at],
    )?;
    Ok(format!("{}-{}", &code[..5], &code[5..]))
}

/// Swaps a code for a key. `None` when it is unknown, used or expired.
fn redeem(app: &SharedApp, code: &str) -> Result<Option<(Grantee, String, String)>> {
    let code = util::sha256_hex(normalise_code(code));
    // A rename that comes between the two steps leaves the code unused, so that it is read again.
    for _ in 0..3 {
        let Some((to, by)) = read_code(app, &code)? else { return Ok(None) };
        let grants = grants(app, &to)?;
        if let Some((id, token)) = use_code(app, &code, &to, &grants, &by)? {
            return Ok(Some((to, id, token)));
        }
    }
    Ok(None)
}

const USABLE: &str = "code=?1 AND used_at IS NULL AND expires_at>=?2";

/// What a usable code is for, and who made it.
fn read_code(app: &SharedApp, code: &str) -> Result<Option<(Grantee, String)>> {
    let read = |r: &Row| Ok((Grantee { agent: r.get(0)?, project: r.get(1)?, client: r.get(2)? }, r.get(3)?));
    app.store.with(|c| {
        let sql = format!("SELECT agent, project, client, created_by FROM pair_codes WHERE {USABLE}");
        Ok(c.query_row(&sql, params![code, util::now()], read).optional()?)
    })
}

/// Uses the code up and inserts its key, provided it is still for the same agent and project.
fn use_code(
    app: &SharedApp,
    code: &str,
    to: &Grantee,
    grants: &[String],
    by: &str,
) -> Result<Option<(String, String)>> {
    app.store.tx(|tx| {
        let sql = format!("UPDATE pair_codes SET used_at=?2 WHERE {USABLE} AND agent=?3 AND project IS ?4");
        if tx.execute(&sql, params![code, util::now(), to.agent, to.project])? == 0 {
            return Ok(None);
        }
        insert_key(tx, to, grants, by).map(Some)
    })
}

// ---- HTTP ----

/// `POST /connect`, `/connect/register`, `/pairing/code`.
pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/connect", post(connect))
        .route("/connect/register", post(register))
        .route("/connect/register/{id}", get(poll))
        .route("/pairing/code", post(code_form))
}

fn no_store(status: u16, body: Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn refusal(e: Error) -> Response {
    if e.status == 500 {
        return e.into_response();
    }
    no_store(e.status, json!({"error": e.code, "error_description": e.message}))
}

fn check_limit(app: &SharedApp, bucket: &str, client: &Client) -> Result<()> {
    guard::attempt_allowed(app, bucket, client.ip)
        .map_err(|_| Error::new(429, "slow_down", "Too many tries from this address. Wait ten minutes."))
}

fn record(app: &SharedApp, client: &Client, action: &str, agent: &str, outcome: &str, detail: &str) {
    let entry = audit::Entry {
        origin: "connect".into(),
        source: agent.into(),
        client: client.ip.to_string(),
        destination: "core".into(),
        action: action.into(),
        target: agent.into(),
        ..Default::default()
    };
    audit::record(app, entry.outcome(outcome, detail));
}

async fn connect(State(app): State<SharedApp>, client: Client, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    match exchange(&app, &client, body["code"].as_str().unwrap_or_default()).await {
        Ok(body) => no_store(200, body),
        Err(e) => refusal(e),
    }
}

async fn exchange(app: &SharedApp, client: &Client, code: &str) -> Result<Value> {
    check_limit(app, PAIRING_FAILURE, client)?;
    let Some((to, key_id, key)) = redeem(app, code)? else {
        guard::attempt_failed(app, PAIRING_FAILURE, client.ip);
        record(app, client, "connect_redeem", "", "refused", "invalid_grant");
        return Err(Error::new(
            400,
            "invalid_grant",
            "This code is unknown, used or expired. Ask the owner for a new one.",
        ));
    };
    record(app, client, "connect_redeem", &to.agent, "ok", &key_id);
    app.bus.emit(Event::Changed { topic: "tokens" });
    messaging::flush_owner_queue(app).await;
    let url = |path: &str| client.base.as_ref().map(|base| format!("{base}{path}"));
    Ok(json!({
        "agent": to.agent,
        "project": to.project,
        "client": to.client,
        "key_id": key_id,
        "key": key,
        "mcp_url": url("/mcp"),
        "inbox_events_url": url("/inbox/events"),
        "header": "Authorization: Bearer <key>",
        "note": "Save the key now; it is not shown again. The owner can revoke it at /tokens.",
    }))
}

#[derive(Deserialize)]
struct Registration {
    agent: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    client: Option<String>,
}

async fn register(State(app): State<SharedApp>, client: Client, body: Bytes) -> Response {
    let made = check_limit(&app, PAIRING_REQUEST, &client).and_then(|()| {
        guard::attempt_failed(&app, PAIRING_REQUEST, client.ip);
        open_request(&app, &client, &body).map_err(|e| {
            // Whatever is wrong with the request, clients know one code for it.
            if e.status < 500 { Error::invalid(e.message) } else { e }
        })
    });
    match made {
        Ok(body) => no_store(200, body),
        Err(e) => refusal(e),
    }
}

fn open_request(app: &SharedApp, client: &Client, body: &[u8]) -> Result<Value> {
    let asked: Registration =
        serde_json::from_slice(body).map_err(|_| Error::invalid("Send a JSON object with the agent name."))?;
    let to = Grantee::new(app, &asked.agent, asked.project.as_deref(), asked.client.as_deref())?;
    let base = client.base.as_ref().ok_or_else(|| Error::invalid("This server has no public address yet."))?;
    let id = hex::encode_upper(util::random_bytes::<8>());
    let poll_token = util::token(32);
    let place = to.project.as_ref().map_or_else(String::new, |p| format!(" for project {p}"));
    let named = to.client.as_ref().map_or_else(String::new, |c| format!(" It calls itself \"{c}\"."));
    let field = Field {
        name: "approve_pairing".into(),
        label: format!("Something asks to act as agent:{}{place}.{named} It gets its own key.", to.agent),
        kind: Kind::Approval,
    };
    let then = Then { owner: "pairing".into(), data: json!({"request": id}) };
    let (code, expires_at) =
        claims::new_code(app, &format!("Connect {} to crabwire", to.agent), vec![field], then, false)?;
    app.store.tx(|tx| {
        tx.execute("DELETE FROM pair_requests WHERE expires_at<?1", [util::now() - 86_400.0])?;
        tx.execute(
            "INSERT INTO pair_requests (id, token, agent, project, client, expires_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![id, util::sha256_hex(&poll_token), to.agent, to.project, to.client, expires_at],
        )?;
        Ok(())
    })?;
    record(app, client, "connect_register", &to.agent, "ok", "");
    Ok(json!({
        "approve_link": format!("{base}/claim/{code}"),
        "poll_url": format!("{base}/connect/register/{id}"),
        "poll_token": poll_token,
        "expires_in_s": REQUEST_LIFE as u64,
        "do": format!(
            "Show the owner the approve link for agent:{}. Then read poll_url every few seconds with poll_token as \
             bearer token, and send the code you get to POST {base}/connect.",
            to.agent
        ),
    }))
}

/// The owner approved a request on its claim page.
fn approve_request(app: &SharedApp, data: &Value) -> Result<()> {
    let id = data["request"].as_str().unwrap_or_default();
    let now = util::now();
    let agent: Option<String> = app.store.with(|c| {
        Ok(c.query_row(
            "UPDATE pair_requests SET approved_at=?2 WHERE id=?1 AND approved_at IS NULL AND expires_at>=?2
             RETURNING agent",
            params![id, now],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    let agent = agent.ok_or_else(|| Error::new(410, "claim_unavailable", "This request has expired."))?;
    let entry = audit::Entry::by(&Caller::system("console"), "core", "connect_register").target(agent);
    audit::record(app, entry.outcome("ok", "approved"));
    Ok(())
}

enum Poll {
    Unknown,
    Pending,
    Approved(String),
    Used,
    Expired,
}

async fn poll(State(app): State<SharedApp>, client: Client, Path(id): Path<String>) -> Response {
    let bearer = client.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let token = bearer.split_once(' ').filter(|(s, _)| s.eq_ignore_ascii_case("bearer")).map_or("", |(_, t)| t.trim());
    match check_request(&app, &id, token) {
        Ok(Poll::Pending) => no_store(202, json!({"status": "pending"})),
        Ok(Poll::Approved(code)) => no_store(200, json!({"status": "approved", "code": code})),
        Ok(Poll::Used) => no_store(410, json!({"status": "used"})),
        Ok(Poll::Expired) => no_store(410, json!({"status": "expired"})),
        Ok(Poll::Unknown) => {
            if let Err(e) = check_limit(&app, PAIRING_FAILURE, &client) {
                return refusal(e);
            }
            guard::attempt_failed(&app, PAIRING_FAILURE, client.ip);
            refusal(Error::not_found("There is no such pairing request, or the poll token is wrong."))
        }
        Err(e) => refusal(e),
    }
}

/// State of a request. The code is made when it is first collected, so it is never stored in the clear.
fn check_request(app: &SharedApp, id: &str, token: &str) -> Result<Poll> {
    let token = util::sha256_hex(token);
    app.store.tx(|tx| {
        let row = tx
            .query_row(
                "SELECT token, agent, project, client, expires_at, approved_at, collected_at
                 FROM pair_requests WHERE id=?1",
                [id],
                |r| {
                    let to = Grantee { agent: r.get(1)?, project: r.get(2)?, client: r.get(3)? };
                    let times: (f64, Option<f64>, Option<f64>) = (r.get(4)?, r.get(5)?, r.get(6)?);
                    Ok((r.get::<_, String>(0)?, to, times))
                },
            )
            .optional()?;
        let Some((_, to, times)) = row.filter(|(want, ..)| util::ct_eq(want, &token)) else {
            return Ok(Poll::Unknown);
        };
        let now = util::now();
        Ok(match times {
            (_, _, Some(_)) => Poll::Used,
            (_, Some(approved), None) if now <= approved + REQUEST_LIFE => {
                tx.execute("UPDATE pair_requests SET collected_at=?2 WHERE id=?1", params![id, now])?;
                Poll::Approved(insert_code(tx, &to, "owner", approved + REQUEST_LIFE)?)
            }
            (expires, None, None) if now <= expires => Poll::Pending,
            _ => Poll::Expired,
        })
    })
}

/// The owner's form: shows a code once, or says that the key was left for the agent.
async fn code_form(State(app): State<SharedApp>, form: OwnerForm) -> Response {
    let field = |name: &str| form.fields.get(name).map(String::as_str);
    let who = form.owner.caller();
    let made = connect_code(
        &app,
        &who,
        CodeArgs {
            agent: field("agent").unwrap_or_default().into(),
            project: field("project").map(str::to_string),
            client: None,
            deliver: field("deliver") == Some("1"),
        },
    )
    .await;
    match made {
        Ok(made) => {
            let agent = escape(made["agent"].as_str().unwrap_or_default());
            let body = match made["code"].as_str() {
                Some(code) => format!(
                    "<p>Give this code to {agent}. It works once, within 10 minutes.</p>\
                     <pre class=\"code\"><code>{code}</code></pre><p class=\"note\">It is not shown again.</p>"
                ),
                None => format!(
                    "<p>{agent} has a new key. Ask it to call secrets_get(name=\"{}\") to collect it.</p>",
                    escape(made["secret"].as_str().unwrap_or_default())
                ),
            };
            {
                let body = format!("{body}<p><a href=\"/agents\">Back to agents</a></p>");
                guard::page(&app, StatusCode::OK, "Pairing", &body, "'none'")
            }
        }
        Err(e) if e.status == 500 => e.into_response(),
        Err(e) => guard::message(&app, StatusCode::BAD_REQUEST, "No code was made", &e.message),
    }
}

// ---- Tools ----

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    let out = match tool {
        "connect_code" => connect_code(app, who, crate::types::args(args)?).await?,
        "connect_list" => list(app, args["include_revoked"] == true)?,
        "connect_revoke" => revoke(app, who, args["key_id"].as_str(), args["agent"].as_str())?,
        "agent_rename" => {
            rename(app, who, args["old"].as_str().unwrap_or_default(), args["new"].as_str().unwrap_or_default())?
        }
        "__claimed" if who.auth == AuthKind::Internal => {
            approve_request(app, &args["data"])?;
            Value::Null
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    };
    Ok(out.into())
}

#[derive(Deserialize)]
struct CodeArgs {
    agent: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    deliver: bool,
}

async fn connect_code(app: &SharedApp, who: &Caller, args: CodeArgs) -> Result<Value> {
    let to = Grantee::new(app, &args.agent, args.project.as_deref(), args.client.as_deref())?;
    let entry = audit::Entry::by(who, "core", "connect_code").target(&to.agent);
    if args.deliver && can_collect(app, &to.agent)? {
        let (key_id, key) = issue(app, &to.agent, to.project.as_deref(), to.client.as_deref(), &who.agent)?;
        let secret = format!("pairing:{key_id}");
        claims::deliver_to_agent(app, &to.agent, &secret, &key)?;
        audit::record(app, entry.outcome("ok", format!("delivered {key_id}")));
        messaging::flush_owner_queue(app).await;
        let step = format!("Ask {} to call secrets_get(name=\"{secret}\") and to save the key it gets.", to.agent);
        return Ok(json!({
            "agent": to.agent, "project": to.project, "client": to.client, "key_id": key_id, "secret": secret,
            "next": {"by": "you", "do": step, "secret": secret},
        }));
    }
    let code = app.store.tx(|tx| insert_code(tx, &to, &who.agent, util::now() + CODE_LIFE))?;
    audit::record(app, entry);
    let base = app.cfg.public_url().unwrap_or_default();
    let body = format!("{{\"code\": \"{code}\"}}");
    Ok(json!({
        "code": code, "agent": to.agent, "project": to.project, "client": to.client,
        "expires_in_s": CODE_LIFE as u64,
        "redeem": format!("POST {base}/connect with {body}"),
        "curl": format!("curl -s -X POST {base}/connect -H 'content-type: application/json' -d '{body}'"),
    }))
}

/// True when the agent already has a sign-in that may call `secrets_get`.
fn can_collect(app: &SharedApp, agent: &str) -> Result<bool> {
    if !access::may_use(app, agent, "secrets_get")? {
        return Ok(false);
    }
    let static_key = access::inbox_agent(app, agent).is_none() && app.cfg.static_keys().contains_key(agent);
    Ok(static_key || has_oauth(app, agent)? || agents(app)?.iter().any(|a| a == agent))
}

fn has_oauth(app: &SharedApp, agent: &str) -> Result<bool> {
    Ok(oauth::clients(app)?.iter().any(|c| c["agent"] == agent))
}

fn list(app: &SharedApp, include_revoked: bool) -> Result<Value> {
    let rows = keys(app, include_revoked)?.into_iter().map(|k| {
        json!({
            "id": k.key.id, "agent": k.key.agent, "project": k.key.project, "client": k.key.client,
            "created_by": k.created_by, "created_at": util::iso(k.created_at),
            "last_used_at": k.last_used_at.map(util::iso), "revoked_at": k.revoked_at.map(util::iso),
        })
    });
    Ok(json!({"keys": rows.collect::<Vec<_>>()}))
}

/// Revokes one key, or all keys of an agent. A key that was revoked before counts as 0.
fn revoke(app: &SharedApp, who: &Caller, key_id: Option<&str>, agent: Option<&str>) -> Result<Value> {
    let (key_id, agent) = (key_id.map(str::trim), agent.map(|a| a.trim().to_lowercase()));
    let (key_id, agent) = (key_id.filter(|s| !s.is_empty()), agent.filter(|s| !s.is_empty()));
    if key_id.is_none() && agent.is_none() {
        return Err(Error::invalid("Give key_id or agent; connect_list shows both."));
    }
    let revoked: Vec<(String, String)> = app.store.tx(|tx| {
        let matches = "(?1 IS NULL OR id=?1) AND (?2 IS NULL OR agent=?2)";
        let known: bool = tx.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM pair_keys WHERE {matches})"),
            params![key_id, agent],
            |r| r.get(0),
        )?;
        if !known {
            return Err(Error::not_found("No key matches; connect_list shows the keys."));
        }
        let sql =
            format!("UPDATE pair_keys SET revoked_at=?3 WHERE revoked_at IS NULL AND {matches} RETURNING id, agent");
        let mut q = tx.prepare(&sql)?;
        let rows = q.query_map(params![key_id, agent, util::now()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let rows = rows.collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        for (id, _) in &rows {
            claims::withdraw(tx, &format!("pairing:{id}"))?;
        }
        Ok(rows)
    })?;
    for (id, agent) in &revoked {
        let entry = audit::Entry::by(who, "core", "connect_revoke").target(agent);
        audit::record(app, entry.outcome("ok", id));
        app.bus.emit(Event::Access { agent: agent.clone() });
    }
    app.bus.emit(Event::Changed { topic: "tokens" });
    Ok(json!({"revoked": revoked.len()}))
}

/// Ends all access of an agent and drops what leads to it; its messages, notes and limits stay. Codes:
/// `agent_not_found`, `agent_from_config`.
pub fn remove(app: &SharedApp, who: &Caller, agent: &str) -> Result<()> {
    if agents::keyed(app).any(|name| name == agent) || app.cfg.static_keys().contains_key(agent) {
        return Err(Error::new(
            409,
            "agent_from_config",
            format!("The key of {agent} is in the settings of the server."),
        ));
    }
    let webhooks = grok_routine::webhooks_of(app, agent)?;
    app.store.tx(|tx| {
        let sql = "UPDATE pair_keys SET revoked_at=?2 WHERE revoked_at IS NULL AND agent=?1";
        let keys = tx.execute(sql, params![agent, util::now()])?;
        let signed_in = oauth::remove_agent(tx, agent)?;
        if keys == 0 && !signed_in {
            return Err(Error::new(404, "agent_not_found", format!("There is no agent named {agent}.")));
        }
        for table in ["pair_codes", "pair_requests", "claim_delivered", "muse_hooks"] {
            tx.execute(&format!("DELETE FROM {table} WHERE agent=?1"), [agent])?;
        }
        grok_routine::remove_agent(tx, agent)?;
        routes::remove_agent(tx, agent)?;
        targets::remove_agent(tx, agent)
    })?;
    for (block, name) in webhooks {
        grok_routine::console_remove(app, who, &name, Some(&block))?;
    }
    audit::record(app, audit::Entry::by(who, "core", "agent_remove").target(agent));
    targets::invalidate(app);
    app.bus.emit(Event::Access { agent: agent.into() });
    for topic in ["agents", "routes", "aliases", "tokens"] {
        app.bus.emit(Event::Changed { topic });
    }
    Ok(())
}

// ---- Renames ----

fn rename(app: &SharedApp, who: &Caller, old: &str, new: &str) -> Result<Value> {
    let (old, new) = (old.trim().to_lowercase(), new.trim().to_lowercase());
    if !agents::valid_name(&new) {
        return Err(Error::invalid(format!("'{new}' cannot be an agent name.")));
    }
    if old == new {
        return Err(Error::invalid("The new name is the same as the old one."));
    }
    if app.cfg.static_keys().contains_key(&old) {
        return Err(Error::conflict(format!("{old} signs in with a static key, which fixes its name.")));
    }
    if named_in_config(app, &old) || super::visibility::names_agent(app, &old) {
        return Err(Error::conflict(format!("{old} is named in the configuration file; change the name there.")));
    }
    if in_use(app, &new)? {
        return Err(Error::conflict(format!("The name {new} is in use.")));
    }
    if !in_use(app, &old)? {
        return Err(Error::not_found(format!("There is no agent named {old}.")));
    }
    let keys = app.store.tx(|tx| {
        let keys: u64 =
            tx.query_row("SELECT count(*) FROM pair_keys WHERE agent=?1 AND revoked_at IS NULL", [&old], |r| r.get(0))?;
        let (from, to) = (format!("agent:{old}"), format!("agent:{new}"));
        rename_grant(tx, &from, &to)?;
        memory::rename_scope(tx, &from, &to)?;
        conversations::rename_agent(tx, &old, &new)?;
        inbox::rename_agent(tx, &old, &new)?;
        routes::rename_agent(tx, &old, &new)?;
        access::rename_agent(tx, &old, &new)?;
        wakes::rename_agent(tx, &old, &new)?;
        files::rename_agent(tx, &old, &new)?;
        targets::rename_agent(tx, &old, &new)?;
        visibility::rename_agent(tx, &old, &new)?;
        super::modes::rename_agent(tx, &old, &new)?;
        events::rename_agent(tx, &old, &new)?;
        blocks::rename_agent(tx, &old, &new)?;
        agents::choose_name(tx, &old, &new)?;
        for table in Store::tables_with(tx, "agent")? {
            tx.execute(&format!("UPDATE OR REPLACE \"{table}\" SET agent=?2 WHERE agent=?1"), [&old, &new])?;
        }
        Ok(keys)
    })?;
    audit::record(app, audit::Entry::by(who, "core", "agent_rename").target(&old).outcome("ok", &new));
    targets::invalidate(app);
    app.bus.emit(Event::Access { agent: old.clone() });
    for topic in ["agents", "connections", "routes", "memory", "visibility", "tokens", "webhooks"] {
        app.bus.emit(Event::Changed { topic });
    }
    Ok(json!({"old": old, "new": new, "keys": keys}))
}

/// The name of a Grok Bot. It signs in as Cursor does, so it is called `cursor` until it sets itself up: then it is
/// renamed to `grok-bot`, or to `grok-bot-2` and so on when there is one.
pub(super) fn name_grok_bot(app: &SharedApp, who: &Caller) -> Result<String> {
    static TAKEN_FOR_CURSOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^cursor(-[0-9a-f]{12}(-[0-9]+)?)?$").unwrap());
    if who.auth != AuthKind::Oauth || !TAKEN_FOR_CURSOR.is_match(&who.agent) || !has_oauth(app, &who.agent)? {
        return Ok(who.agent.clone());
    }
    for n in 1..100 {
        let name = if n == 1 { "grok-bot".to_string() } else { format!("grok-bot-{n}") };
        if !in_use(app, &name)? {
            rename(app, who, &who.agent, &name)?;
            return Ok(name);
        }
    }
    Ok(who.agent.clone())
}

/// Moves a memory grant in every key.
pub(super) fn rename_grant(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    let mut q = tx.prepare("SELECT id, grants FROM pair_keys")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    for (id, grants) in rows {
        let mut grants: Vec<String> = serde_json::from_str(&grants)?;
        if let Some(grant) = grants.iter_mut().find(|g| *g == from) {
            *grant = to.to_string();
            tx.execute("UPDATE pair_keys SET grants=?2 WHERE id=?1", [&id, &serde_json::to_string(&grants)?])?;
        }
    }
    Ok(())
}

/// Takes a deleted project out of every key. Open codes and requests for it go, because without a project they would
/// give a key for everything.
pub(super) fn remove_project(tx: &Transaction, slug: &str) -> Result<()> {
    tx.execute("DELETE FROM pair_codes WHERE project=?1 AND used_at IS NULL", [slug])?;
    tx.execute("DELETE FROM pair_requests WHERE project=?1", [slug])?;
    tx.execute(
        "UPDATE pair_keys SET grants=(SELECT json_group_array(value) FROM json_each(grants) WHERE value<>?1)
         WHERE EXISTS (SELECT 1 FROM json_each(grants) WHERE value=?1)",
        [format!("project:{slug}")],
    )?;
    Ok(())
}

/// True when anything knows an agent of this name: a credential, a code, the registry or the configuration.
fn in_use(app: &SharedApp, name: &str) -> Result<bool> {
    let paired: bool = app.store.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS (SELECT 1 FROM pair_keys WHERE agent=?1)
                 OR EXISTS (SELECT 1 FROM pair_codes WHERE agent=?1 AND used_at IS NULL AND expires_at>=?2)",
            params![name, util::now()],
            |r| r.get(0),
        )?)
    })?;
    Ok(paired
        || app.cfg.static_keys().contains_key(name)
        || agents::is_known(app, name)?
        || agents::registry(app).iter().any(|a| a.name == name)
        || has_oauth(app, name)?
        || named_in_config(app, name))
}

/// Looks for the agent in the settings that name agents: `auth`, `agents` and every `agent` member. Elsewhere only
/// `agent:<name>` counts.
fn named_in_config(app: &SharedApp, name: &str) -> bool {
    fn mentions(v: &Value, name: &str, inside: bool) -> bool {
        let is_name =
            |s: &str| s.strip_prefix("agent:") == Some(name) || (inside && s.to_lowercase().replace('_', "-") == name);
        match v {
            Value::String(s) => is_name(s),
            Value::Array(items) => items.iter().any(|v| mentions(v, name, inside)),
            Value::Object(map) => map.iter().any(|(k, v)| {
                let inside = inside || ["auth", "agent", "agents"].contains(&k.as_str());
                is_name(k) || mentions(v, name, inside)
            }),
            _ => false,
        }
    }
    mentions(&app.cfg.root, name, false)
}

#[cfg(test)]
mod tests;
