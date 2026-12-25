//! Sealed credentials and the one-time links the owner enters them through (docs/spec/20-http-auth.md section 8).

use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{access, audit, notices},
    http::login,
    types::*,
    util,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

mod pages;
mod rules;

pub use pages::routes;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS claim_links (
    seq INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, title TEXT NOT NULL, fields TEXT NOT NULL,
    owner TEXT NOT NULL, data TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL NOT NULL, used_at REAL
);
CREATE TABLE IF NOT EXISTS claim_names (
    name TEXT NOT NULL, seq INTEGER NOT NULL REFERENCES claim_links(seq) ON DELETE CASCADE,
    replaces TEXT, PRIMARY KEY (name, seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS claim_names_seq ON claim_names(seq);
CREATE TABLE IF NOT EXISTS claim_secrets (
    name TEXT PRIMARY KEY, value BLOB NOT NULL, version TEXT NOT NULL, saved_at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS claim_delivered (
    agent TEXT NOT NULL, name TEXT NOT NULL, value BLOB NOT NULL, created_at REAL NOT NULL, PRIMARY KEY (agent, name)
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["secrets_get"];

pub const LINK_LIFE: f64 = 1800.0;
/// Names with this prefix are for the server itself and never resolve through [`secret`].
const RESERVED: &str = "CRABWIRE_INTERNAL_";
const KEY_NOTICE: &str = "sealed-key";

/// Input rule for one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Token,
    Id,
    Url,
    PrivateUrl,
    Pem,
    Json,
    WebhookSecret,
    WebhookKey,
    Approval,
    Reveal,
}

impl Kind {
    /// Approvals and reveals have no value to save.
    fn stores(self) -> bool {
        !matches!(self, Self::Approval | Self::Reveal)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    /// Credential name, `[A-Za-z_][A-Za-z0-9_]{0,127}`.
    pub name: String,
    pub label: String,
    pub kind: Kind,
}

/// Who finishes the claim. Its `call_tool` (or the module's `call`) gets `__check_claim` with `{names, data, values}`
/// before the values are saved, where an error refuses them, and `__claimed` with `{names, data}` afterwards.
/// A handler that answers `Unknown tool` is skipped.
#[derive(Debug, Clone, Default)]
pub struct Then {
    /// Block name or core module that finishes the claim; empty for none.
    pub owner: String,
    pub data: Value,
}

/// A link that can still be used.
#[derive(Debug, Clone)]
pub struct OpenLink {
    pub id: i64,
    pub title: String,
    pub fields: Vec<Field>,
    pub then: Then,
    pub created_at: f64,
    pub expires_at: f64,
}

impl OpenLink {
    fn names(&self) -> Vec<&str> {
        self.fields.iter().map(|f| f.name.as_str()).collect()
    }
    fn is(&self, kind: Kind) -> bool {
        self.fields.iter().all(|f| f.kind == kind)
    }
    fn stores(&self) -> bool {
        self.fields.iter().any(|f| f.kind.stores())
    }
}

// ---- Links ----

/// Creates a link. Returns `(url, expires_at)`. Older links for the same names are resolved when one is saved.
pub fn create_link(app: &SharedApp, title: &str, fields: Vec<Field>, then: Then) -> Result<(String, f64)> {
    link_url(app, title, fields, then, false)
}

/// Like [`create_link`], for a credential that a provider refused: the link stops working when any of its
/// credentials changes in another way, so it cannot overwrite a newer value.
pub fn create_replacement_link(app: &SharedApp, title: &str, fields: Vec<Field>, then: Then) -> Result<(String, f64)> {
    link_url(app, title, fields, then, true)
}

fn link_url(app: &SharedApp, title: &str, fields: Vec<Field>, then: Then, replaces: bool) -> Result<(String, f64)> {
    let base = app.cfg.public_url();
    let base = base.ok_or_else(|| Error::invalid("Set public_url before you make links for the owner."))?;
    let (code, expires_at) = new_code(app, title, fields, then, replaces)?;
    Ok((format!("{base}/claim/{code}"), expires_at))
}

/// Stores a link and returns its secret code and expiry.
pub(super) fn new_code(
    app: &SharedApp,
    title: &str,
    fields: Vec<Field>,
    then: Then,
    replaces: bool,
) -> Result<(String, f64)> {
    check_fields(&fields)?;
    if !login::has_method(app)? && owner_key(app).is_none() && !login::ever_signed_in(app)? {
        return Err(Error::invalid(
            "token links need owner sign-in configured; set CRABWIRE_KEY_OWNER, a passkey, OIDC or Cloudflare Access",
        ));
    }
    let code = util::token(32);
    let now = util::now();
    let expires_at = now + LINK_LIFE;
    app.store.tx(|tx| {
        tx.execute("DELETE FROM claim_links WHERE expires_at<?1", [now - 86_400.0])?;
        tx.execute(
            "INSERT INTO claim_links (code, title, fields, owner, data, created_at, expires_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                util::sha256_hex(&code),
                title,
                serde_json::to_string(&fields)?,
                then.owner,
                then.data.to_string(),
                now,
                expires_at
            ],
        )?;
        let seq = tx.last_insert_rowid();
        for field in &fields {
            let version = if replaces { Some(version(tx, &field.name)?) } else { None };
            tx.execute("INSERT INTO claim_names VALUES (?1,?2,?3)", params![field.name, seq, version])?;
        }
        Ok(())
    })?;
    app.bus.emit(Event::Changed { topic: "tokens" });
    Ok((code, expires_at))
}

fn check_fields(fields: &[Field]) -> Result<()> {
    let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    if fields.is_empty() || names.len() != fields.len() {
        return Err(Error::invalid("a claim link needs one or more fields with different names"));
    }
    if fields.iter().any(|f| f.kind == Kind::Reveal) && !fields.iter().all(|f| f.kind == Kind::Reveal) {
        return Err(Error::invalid("a link either shows values or takes them"));
    }
    match names.iter().find(|n| !valid_name(n) || ["csrf", "owner_key"].contains(n)) {
        Some(name) => Err(Error::invalid(format!("'{name}' is not a usable credential name"))),
        None => Ok(()),
    }
}

fn valid_name(name: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    (1..=128).contains(&name.len()) && !name.as_bytes()[0].is_ascii_digit() && name.bytes().all(word)
}

/// Current version of a stored credential; empty when none is stored.
fn version(c: &Connection, name: &str) -> Result<String> {
    let found = c.query_row("SELECT version FROM claim_secrets WHERE name=?1", [name], |r| r.get(0)).optional()?;
    Ok(found.unwrap_or_default())
}

const OPEN: &str = "used_at IS NULL AND expires_at>=?1 AND NOT EXISTS (
    SELECT 1 FROM claim_names n LEFT JOIN claim_secrets s ON s.name=n.name
    WHERE n.seq=claim_links.seq AND n.replaces IS NOT NULL AND n.replaces<>coalesce(s.version, ''))";

fn read_links(c: &Connection, filter: &str, value: &dyn rusqlite::ToSql) -> Result<Vec<OpenLink>> {
    let sql = format!(
        "SELECT seq, title, fields, owner, data, created_at, expires_at FROM claim_links
         WHERE {OPEN} AND {filter} ORDER BY seq DESC"
    );
    let mut q = c.prepare(&sql)?;
    let mut rows = q.query(params![util::now(), value])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        out.push(OpenLink {
            id: r.get(0)?,
            title: r.get(1)?,
            fields: serde_json::from_str(&r.get::<_, String>(2)?)?,
            then: Then { owner: r.get(3)?, data: serde_json::from_str(&r.get::<_, String>(4)?)? },
            created_at: r.get(5)?,
            expires_at: r.get(6)?,
        });
    }
    Ok(out)
}

fn find(c: &Connection, code: &str) -> Result<Option<OpenLink>> {
    Ok(read_links(c, "code=?2", &util::sha256_hex(code))?.pop())
}

/// Usable links, newest first.
pub fn open_links(app: &SharedApp) -> Result<Vec<OpenLink>> {
    app.store.with(|c| read_links(c, "?2", &1))
}

/// True while the owner has a usable link for this credential.
pub fn has_open_link(app: &SharedApp, name: &str) -> Result<bool> {
    let by_name = "seq IN (SELECT seq FROM claim_names WHERE name=?2)";
    app.store.with(|c| Ok(!read_links(c, by_name, &name)?.is_empty()))
}

pub fn close_links(app: &SharedApp, name: &str) -> Result<()> {
    app.store.with(|c| close_links_until(c, name, i64::MAX))
}

fn close_links_until(c: &Connection, name: &str, last: i64) -> Result<()> {
    c.execute(
        "UPDATE claim_links SET used_at=?3
         WHERE used_at IS NULL AND seq<=?2 AND seq IN (SELECT seq FROM claim_names WHERE name=?1)",
        params![name, last, util::now()],
    )?;
    Ok(())
}

/// Uses the link up and stores its values, all or nothing. `false` when it is no longer usable.
fn redeem(app: &SharedApp, code: &str, link: &OpenLink, values: &[(String, String)]) -> Result<bool> {
    app.store.tx(|tx| {
        if find(tx, code)?.is_none() {
            return Ok(false);
        }
        tx.execute("UPDATE claim_links SET used_at=?2 WHERE seq=?1", params![link.id, util::now()])?;
        for (name, value) in values {
            put_secret(app, tx, name, value)?;
            close_links_until(tx, name, link.id)?;
        }
        Ok(true)
    })
}

/// Makes an approval usable again after its follow-up failed.
fn reopen(app: &SharedApp, link: &OpenLink) -> Result<()> {
    app.store.with(|c| {
        c.execute("UPDATE claim_links SET used_at=NULL WHERE seq=?1", [link.id])?;
        Ok(())
    })
}

/// Calls the block or core module that owns the claim. `None` when it has no such handler.
async fn call_owner(app: &SharedApp, link: &OpenLink, tool: &str, mut args: Map<String, Value>) -> Result<Option<()>> {
    args.insert("names".into(), json!(link.names()));
    args.insert("data".into(), link.then.data.clone());
    let args = Value::Object(args);
    let who = Caller::system("console");
    let owner = link.then.owner.as_str();
    let answer = match app.blocks().get(owner) {
        Some(block) => block.call_tool(app, &who, tool, args).await,
        None => match owner {
            "" => return Ok(None),
            "pairing" => super::pairing::call(app, &who, tool, args).await,
            "connect" => super::connect::call(app, &who, tool, args).await,
            "memory" => super::memory::call(app, &who, tool, args).await,
            "access" => access::call(app, &who, tool, args).await,
            "delivery" => super::delivery::call(app, &who, tool, args).await,
            _ => Err(Error::internal(format!("claim owner '{owner}' does not exist"))),
        },
    };
    match answer {
        Ok(_) => Ok(Some(())),
        Err(e) if e.status == 404 && e.message.starts_with("Unknown tool") => Ok(None),
        Err(e) => Err(e),
    }
}

// ---- Stored credentials ----

fn put_secret(app: &SharedApp, c: &Connection, name: &str, value: &str) -> Result<()> {
    let sealed = app.sealer.seal(&format!("secret:{name}"), value.as_bytes());
    c.execute(
        "INSERT OR REPLACE INTO claim_secrets VALUES (?1,?2,?3,?4)",
        params![name, sealed, util::token(9), util::now()],
    )?;
    Ok(())
}

/// Stored value, else the environment variable of the same name. Reserved names never resolve here.
pub fn secret(app: &SharedApp, name: &str) -> Option<String> {
    if name.to_ascii_uppercase().starts_with(RESERVED) { None } else { internal_secret(app, name) }
}

/// Internal lookup that also reads reserved names (`CRABWIRE_INTERNAL_...`).
pub fn internal_secret(app: &SharedApp, name: &str) -> Option<String> {
    let sealed: Option<Vec<u8>> = app
        .store
        .with(|c| Ok(c.query_row("SELECT value FROM claim_secrets WHERE name=?1", [name], |r| r.get(0)).optional()?))
        .unwrap_or_else(|e| {
            tracing::error!(name, "credential lookup failed: {e}");
            None
        });
    let stored = sealed.as_ref().and_then(|s| unseal(app, &format!("secret:{name}"), s));
    if sealed.is_some() && stored.is_none() {
        report_unreadable(app);
    }
    stored.or_else(|| app.cfg.env(name).map(str::to_string))
}

fn unseal(app: &SharedApp, place: &str, sealed: &[u8]) -> Option<String> {
    String::from_utf8(app.sealer.open(place, sealed).ok()?).ok()
}

/// Keeps the owner notice about credentials that this instance key cannot open up to date.
fn report_unreadable(app: &SharedApp) {
    let rows = app.store.with(|c| {
        let mut q = c.prepare("SELECT name, value FROM claim_secrets ORDER BY name")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<(String, Vec<u8>)>>>()?)
    });
    let mut names: Vec<String> = rows
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, sealed)| unseal(app, &format!("secret:{name}"), &sealed).is_none().then_some(name))
        .collect();
    names.retain(|n| !n.starts_with(RESERVED));
    if names.is_empty() {
        return notices::clear(app, KEY_NOTICE);
    }
    let text = format!(
        "The file claim-key does not open these stored credentials: {}. Restore that file, or save them again.",
        names.join(", ")
    );
    notices::raise(app, KEY_NOTICE, &text, json!({"names": names}));
}

pub fn store_secret(app: &SharedApp, name: &str, value: &str) -> Result<()> {
    if !valid_name(name) {
        return Err(Error::invalid(format!("'{name}' is not a usable credential name")));
    }
    app.store.tx(|tx| {
        put_secret(app, tx, name, value)?;
        close_links_until(tx, name, i64::MAX)
    })?;
    saved(app);
    Ok(())
}

fn saved(app: &SharedApp) {
    report_unreadable(app);
    app.bus.emit(Event::Changed { topic: "tokens" });
}

pub fn delete_secret(app: &SharedApp, name: &str) -> Result<bool> {
    let deleted = app.store.with(|c| Ok(c.execute("DELETE FROM claim_secrets WHERE name=?1", [name])? > 0))?;
    if deleted {
        saved(app);
    }
    Ok(deleted)
}

/// True when the value came from a claim rather than the environment.
pub fn is_stored(app: &SharedApp, name: &str) -> bool {
    app.store.with(|c| Ok(!version(c, name)?.is_empty())).unwrap_or(false)
}

/// Names of stored credentials with the time each was saved. Reserved names are left out.
pub fn stored_names(app: &SharedApp) -> Result<Vec<(String, f64)>> {
    let mut rows: Vec<(String, f64)> = app.store.with(|c| {
        let mut q = c.prepare("SELECT name, saved_at FROM claim_secrets ORDER BY name")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    rows.retain(|(name, _)| !name.starts_with(RESERVED));
    Ok(rows)
}

/// The owner's static key, while no setting limits it.
pub fn owner_key(app: &SharedApp) -> Option<String> {
    let limited = ["key_scopes", "key_tools", "key_targets", "inbox_keys"]
        .iter()
        .any(|map| app.cfg.get(&format!("auth.{map}.owner")).is_some());
    app.cfg.static_keys().remove("owner").filter(|_| !limited)
}

/// True for the unrestricted owner key. Limits set in the console count too.
pub fn is_owner_key(app: &SharedApp, given: &str) -> Result<bool> {
    if !owner_key(app).is_some_and(|key| util::ct_eq(key, given)) {
        return Ok(false);
    }
    Ok(access::authenticate(app, given)?.is_none_or(|c| c.auth == AuthKind::Key && !c.limits.any()))
}

// ---- Secrets for agents ----

/// Puts a named secret where only `agent` can read it, through `secrets_get`.
pub fn deliver_to_agent(app: &SharedApp, agent: &str, name: &str, value: &str) -> Result<()> {
    let sealed = app.sealer.seal(&format!("delivered:{name}"), value.as_bytes());
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO claim_delivered VALUES (?1,?2,?3,?4)",
            params![agent, name, sealed, util::now()],
        )?;
        Ok(())
    })
}

/// Names of the secrets that `agent` can collect.
pub fn waiting_for(app: &SharedApp, agent: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT name FROM claim_delivered WHERE agent=?1 ORDER BY name")?;
        let rows = q.query_map([agent], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Withdraws a delivered secret, inside the caller's transaction.
pub fn withdraw(tx: &Transaction, name: &str) -> Result<()> {
    tx.execute("DELETE FROM claim_delivered WHERE name=?1", [name])?;
    Ok(())
}

/// Moves delivered secrets when an agent is renamed.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE claim_delivered SET agent=?2 WHERE agent=?1", [from, to])?;
    Ok(())
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    match tool {
        "secrets_get" => secrets_get(app, who, args),
        _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
}

fn secrets_get(app: &SharedApp, who: &Caller, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct Args {
        #[serde(default)]
        name: Option<String>,
    }
    let Args { name } = crate::types::args(args)?;
    if !matches!(who.auth, AuthKind::Key | AuthKind::Oauth | AuthKind::Connect) {
        return Err(Error::forbidden("Only an agent with its own sign-in can collect secrets."));
    }
    if access::in_third_party_window(app, &who.agent) {
        return Err(Error::forbidden(
            "You read text from someone outside a short time ago. Collect secrets in a while, or ask the owner.",
        ));
    }
    let rows: Vec<(String, Vec<u8>)> = app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT name, value FROM claim_delivered WHERE agent=?1 AND (?2 IS NULL OR name=?2) ORDER BY name",
        )?;
        let rows = q.query_map(params![who.agent, name], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut secrets = Map::new();
    for (name, sealed) in rows {
        let Some(value) = unseal(app, &format!("delivered:{name}"), &sealed) else { continue };
        audit::record(app, audit::Entry::by(who, "core", "secret_delivered").target(&name));
        secrets.insert(name, value.into());
    }
    match name {
        Some(name) if secrets.is_empty() => {
            Err(Error::not_found(format!("no secret named '{name}' waits for you; call secrets_get without a name")))
        }
        _ => Ok(json!({"secrets": secrets}).into()),
    }
}

#[cfg(test)]
mod tests;
