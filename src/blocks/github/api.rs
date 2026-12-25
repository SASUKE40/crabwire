//! GitHub credentials and requests: App installation tokens or a personal token, and what is known about them.

use super::{Hub, config, ledger};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        audit,
        claims::{self, Field, Kind, Then},
        notices,
    },
    util,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(10);
/// A token this close to its end is replaced.
const SPARE_S: f64 = 60.0;
/// Least time between two checks of the installations.
const CHECK_EVERY_S: f64 = 60.0;
const REJECTED: &str = "github_rejected";

/// What the server signs in with. Neither variant prints its secret.
#[derive(Clone)]
pub enum Credential {
    App { id: i64, key: EncodingKey, mark: String },
    Pat { token: String, mark: String },
}

impl Credential {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::App { .. } => "app",
            Self::Pat { .. } => "pat",
        }
    }
    /// Recognises this value again without keeping it.
    fn mark(&self) -> &str {
        match self {
            Self::App { mark, .. } | Self::Pat { mark, .. } => mark,
        }
    }
}

struct InstallationToken {
    mark: String,
    permission: &'static str,
    token: String,
    expires_at: f64,
}

/// Account behind a personal token.
#[derive(Clone)]
struct Account {
    mark: String,
    id: Option<i64>,
    /// `None` when GitHub does not say, as for fine-grained tokens.
    scopes: Option<Vec<String>>,
}

/// Outcome of the last look at the installations or at the personal token.
#[derive(Default, Clone)]
pub struct Checks {
    pub at: Option<f64>,
    /// Installation id to `{account, permissions, repositories, permissions_url}`.
    pub installations: BTreeMap<String, Value>,
    /// Repository to the reason why the App cannot act there.
    pub missing: BTreeMap<String, String>,
    pub problem: Option<String>,
}

#[derive(Default)]
pub struct State {
    tokens: Mutex<HashMap<String, InstallationToken>>,
    account: Mutex<Option<Account>>,
    checks: Mutex<Checks>,
    /// Held while checks run, so that parallel calls make one round.
    checking: tokio::sync::Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads an RSA private key: PEM with real or escaped line breaks, or base64 of a PEM.
pub fn rsa_key(raw: &str) -> Option<EncodingKey> {
    let mut pem = raw.trim().replace("\\r", "").replace("\\n", "\n");
    if !pem.starts_with("-----BEGIN ") {
        let compact: String = pem.split_whitespace().collect();
        pem = String::from_utf8(util::b64_decode(&compact)?).ok()?;
    }
    if pem.contains("ENCRYPTED") {
        return None;
    }
    let key = EncodingKey::from_rsa_pem(pem.trim().as_bytes()).ok()?;
    // The parser accepts broken key material; signing does not.
    app_jwt(1, &key).is_ok().then_some(key)
}

/// Token that proves which App is calling, valid for nine minutes.
fn app_jwt(id: i64, key: &EncodingKey) -> Result<String> {
    let now = util::now() as i64;
    let claims = json!({"iat": now - 60, "exp": now + 540, "iss": id.to_string()});
    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, key)
        .map_err(|_| Error::invalid("The GitHub App key cannot sign."))
}

fn refusal(status: StatusCode, repo: &str) -> Error {
    match status.as_u16() {
        401 => Error::upstream("GitHub does not accept the credential. The owner has to replace it."),
        403 | 404 => Error::forbidden(format!(
            "GitHub denied access to {repo}. Check that the credential covers this repository and may write to it."
        )),
        code => Error::upstream(format!("GitHub answered with status {code}.")),
    }
}

/// A path segment pair that is safe in a URL. Names were checked with [`config::repo_name`].
fn repo_path(repo: &str, rest: &str) -> String {
    format!("/repos/{repo}/{rest}")
}

impl Hub {
    async fn request(
        &self,
        app: &SharedApp,
        (method, path): (Method, &str),
        token: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response> {
        let mut request = app
            .net
            .api
            .request(method, format!("{}{path}", self.settings.api_url))
            .timeout(TIMEOUT)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2026-03-10")
            .header("user-agent", "crabwire-GitHub")
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(body);
        }
        // The address is left out: error texts of the client contain it.
        request.send().await.map_err(|_| Error::upstream("GitHub could not be reached."))
    }

    /// The credential in use, and what is wrong with App credentials that are not.
    pub fn credential(&self, app: &SharedApp) -> (Option<Credential>, Option<&'static str>) {
        let (id, key) = (self.settings.app_id(app), claims::secret(app, &self.settings.key_env));
        let problem = match (id, key) {
            (Some(id), Some(raw)) => match rsa_key(&raw) {
                Some(key) => {
                    let mark = util::sha256_hex(format!("{id}|{raw}"));
                    return (Some(Credential::App { id, key, mark }), None);
                }
                None => Some("The private key of the GitHub App is not an unencrypted RSA key."),
            },
            (Some(_), None) => Some("The GitHub App id is set, but its private key is missing."),
            (None, Some(_)) => Some("The private key of a GitHub App is set, but the App id is missing."),
            (None, None) => None,
        };
        let token = claims::secret(app, &self.settings.token_env).map(|t| t.trim().to_string());
        match token.filter(|t| !t.is_empty()) {
            Some(token) => (Some(Credential::Pat { mark: util::sha256_hex(&token), token }), None),
            None => (None, problem),
        }
    }

    // ---- Refused credentials ----

    fn rejected_key(&self) -> String {
        format!("github_credential:{}", self.name())
    }

    pub fn credential_problem(&self, app: &SharedApp) -> Option<String> {
        let (credential, problem) = self.credential(app);
        let Some(credential) = credential else { return problem.map(str::to_string) };
        let refused = app.store.kv_get(REJECTED, self.name()).ok().flatten()?;
        (refused == credential.mark()).then(|| "GitHub does not accept the credential.".to_string())
    }

    /// Remembers a refused credential and tells the owner once, with a link to replace it.
    fn reject(&self, app: &SharedApp, credential: &Credential) -> Result<()> {
        if app.store.kv_get(REJECTED, self.name())?.as_deref() == Some(credential.mark()) {
            return Ok(());
        }
        app.store.kv_set(REJECTED, self.name(), credential.mark())?;
        let entry = audit::Entry::by(&self.settings.caller(), self.name(), "credential_rejected");
        audit::record(app, entry.target(credential.kind()).outcome("refused", "401"));
        let field = |name: &str, label: &str, kind| Field { name: name.into(), label: label.into(), kind };
        let fields = match credential {
            Credential::Pat { .. } => vec![field(&self.settings.token_env, "Token", Kind::Token)],
            Credential::App { .. } => {
                let id = field(&self.settings.app_id_env, "App id", Kind::Id);
                let key = field(&self.settings.key_env, "Private key (PEM)", Kind::Pem);
                if self.settings.has_app_id() { vec![key] } else { vec![id, key] }
            }
        };
        let then = Then { owner: self.name().into(), data: json!({}) };
        let how = match claims::create_replacement_link(app, "Replace the GitHub credential", fields, then) {
            Ok((link, _)) => format!("Save a new one here: {link}"),
            Err(_) => "Call connect(what=\"github\") to save a new one.".to_string(),
        };
        let text = format!("GitHub no longer accepts the saved credential. {how}");
        notices::raise(app, &self.rejected_key(), &text, json!({"block": self.name()}));
        Ok(())
    }

    fn accept_credential(&self, app: &SharedApp) -> Result<()> {
        if app.store.kv_get(REJECTED, self.name())?.is_some() {
            app.store.kv_delete(REJECTED, self.name())?;
        }
        notices::clear(app, &self.rejected_key());
        Ok(())
    }

    /// Follow-up of a saved credential: forgets everything known about the one before.
    pub fn credential_changed(&self, app: &SharedApp) -> Result<()> {
        lock(&self.api.tokens).clear();
        *lock(&self.api.account) = None;
        lock(&self.api.checks).at = None;
        self.accept_credential(app)
    }

    /// Asks GitHub about new values before they replace the saved ones. When GitHub cannot be reached they are
    /// taken as they are.
    pub async fn check_new(&self, app: &SharedApp, values: &Map<String, Value>) -> Result<()> {
        let given = |name: &str| values.get(name).and_then(Value::as_str).map(str::trim);
        let refused = |res: Result<reqwest::Response>| res.is_ok_and(|r| r.status() == StatusCode::UNAUTHORIZED);
        let id = match given(&self.settings.app_id_env) {
            Some(id) => {
                let id = config::id(&id.into());
                Some(id.ok_or_else(|| Error::invalid("That is not the numeric id of a GitHub App."))?)
            }
            None => self.settings.app_id(app),
        };
        if let Some(raw) = given(&self.settings.key_env) {
            let key = rsa_key(raw).ok_or_else(|| {
                Error::invalid("That is not an unencrypted RSA private key. Paste the .pem file of the GitHub App.")
            })?;
            if let Some(id) = id
                && refused(self.request(app, (Method::GET, "/app"), &app_jwt(id, &key)?, None).await)
            {
                return Err(Error::invalid("GitHub does not accept this key for the App id."));
            }
        }
        if let Some(token) = given(&self.settings.token_env)
            && refused(self.request(app, (Method::GET, "/user"), token, None).await)
        {
            return Err(Error::invalid("GitHub does not accept this token."));
        }
        Ok(())
    }

    // ---- App installations ----

    /// The App's installation for a repository, or the configured one, if it can be used.
    async fn installation(&self, app: &SharedApp, credential: &Credential, repo: Option<&str>) -> Result<Value> {
        let Credential::App { id, key, .. } = credential else {
            return Err(Error::internal("installations belong to GitHub Apps"));
        };
        let wanted = self.settings.installation_id(app);
        let (path, what) = match (repo, wanted) {
            (Some(repo), _) => (repo_path(repo, "installation"), repo.to_string()),
            (None, Some(id)) => (format!("/app/installations/{id}"), format!("installation {id}")),
            (None, None) => return Err(Error::invalid("No GitHub repository is registered.")),
        };
        let res = self.request(app, (Method::GET, &path), &app_jwt(*id, key)?, None).await?;
        match res.status() {
            StatusCode::NOT_FOUND => {
                return Err(Error::forbidden(format!("The GitHub App is not installed on {what}.")));
            }
            StatusCode::UNAUTHORIZED => self.reject(app, credential)?,
            _ => {}
        }
        if !res.status().is_success() {
            return Err(refusal(res.status(), &what));
        }
        let found: Value = res.json().await.map_err(|_| Error::upstream("GitHub sent an unreadable answer."))?;
        if wanted.is_some_and(|w| config::id(&found["id"]) != Some(w)) {
            return Err(Error::forbidden(format!("{what} belongs to another installation than the configured one.")));
        }
        if !found["suspended_at"].is_null() {
            return Err(Error::forbidden(format!("The GitHub App installation for {what} is suspended.")));
        }
        Ok(found)
    }

    /// A token that may write to `repo` with the first of `permissions` it can have.
    async fn token(
        &self,
        app: &SharedApp,
        credential: &Credential,
        repo: &str,
        permissions: &[&'static str],
    ) -> Result<String> {
        if let Credential::Pat { token, .. } = credential {
            return Ok(token.clone());
        }
        let now = util::now();
        let cached = lock(&self.api.tokens)
            .get(repo)
            .filter(|t| t.mark == credential.mark() && permissions.contains(&t.permission))
            .filter(|t| t.expires_at - now >= SPARE_S)
            .map(|t| t.token.clone());
        if let Some(token) = cached {
            return Ok(token);
        }
        let found = self.installation(app, credential, Some(repo)).await?;
        let granted = permissions.iter().find(|p| found["permissions"][**p] == "write");
        let permission = *granted.ok_or_else(|| {
            Error::forbidden(format!(
                "The GitHub App needs write access to {} for {repo}. The owner can grant it in the App's settings.",
                permissions.join(" or ")
            ))
        })?;
        let (Credential::App { id, key, .. }, Some(installation)) = (credential, config::id(&found["id"])) else {
            return Err(Error::upstream("GitHub sent an unreadable answer."));
        };
        let name = repo.split_once('/').map_or(repo, |(_, name)| name);
        let body = json!({"repositories": [name], "permissions": {permission: "write"}});
        let path = format!("/app/installations/{installation}/access_tokens");
        let res = self.request(app, (Method::POST, &path), &app_jwt(*id, key)?, Some(&body)).await?;
        if !res.status().is_success() {
            if res.status() == StatusCode::UNAUTHORIZED {
                self.reject(app, credential)?;
            }
            return Err(refusal(res.status(), repo));
        }
        let made: Value = res.json().await.map_err(|_| Error::upstream("GitHub sent an unreadable answer."))?;
        let token = made["token"].as_str().ok_or_else(|| Error::upstream("GitHub sent no token."))?.to_string();
        let expires_at = made["expires_at"].as_str().and_then(util::parse_iso).unwrap_or(now);
        let entry = InstallationToken { mark: credential.mark().into(), permission, token: token.clone(), expires_at };
        lock(&self.api.tokens).insert(repo.into(), entry);
        Ok(token)
    }

    // ---- Personal token ----

    /// Id of the account a personal token acts as, asked once per token. `None` for an App, or when GitHub does not
    /// tell.
    async fn account_id(&self, app: &SharedApp, credential: &Credential) -> Result<Option<i64>> {
        let Credential::Pat { token, mark } = credential else { return Ok(None) };
        if let Some(known) = lock(&self.api.account).as_ref().filter(|a| a.mark == *mark) {
            return Ok(known.id);
        }
        let res = self.request(app, (Method::GET, "/user"), token, None).await?;
        if res.status() == StatusCode::UNAUTHORIZED {
            self.reject(app, credential)?;
            return Err(refusal(res.status(), "the account"));
        }
        if !res.status().is_success() {
            return Err(refusal(res.status(), "the account"));
        }
        let scopes = res.headers().get("x-oauth-scopes").and_then(|v| v.to_str().ok()).map(|list| {
            list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>()
        });
        let user: Value = res.json().await.map_err(|_| Error::upstream("GitHub sent an unreadable answer."))?;
        let id = config::id(&user["id"]);
        *lock(&self.api.account) = Some(Account { mark: mark.clone(), id, scopes });
        self.accept_credential(app)?;
        Ok(id)
    }

    fn account(&self, credential: Option<&Credential>) -> Option<Account> {
        lock(&self.api.account).clone().filter(|a| credential.is_some_and(|c| c.mark() == a.mark))
    }

    /// Scopes of the personal token in use, as far as GitHub shows them.
    pub fn token_scopes(&self, app: &SharedApp) -> Vec<String> {
        self.account(self.credential(app).0.as_ref()).and_then(|a| a.scopes).unwrap_or_default()
    }

    /// `pat_capabilities`; null unless a personal token is used.
    pub fn pat_capabilities(&self, app: &SharedApp) -> Value {
        let (Some(credential @ Credential::Pat { .. }), _) = self.credential(app) else { return Value::Null };
        let account = self.account(Some(&credential));
        let problem = self.credential_problem(app).or_else(|| self.checks().problem.filter(|_| account.is_none()));
        let scopes = account.as_ref().and_then(|a| a.scopes.clone());
        json!({
            "verified": account.is_some(), "scopes": scopes.clone().unwrap_or_default(),
            "scopes_exposed": scopes.is_some(), "problem": problem,
        })
    }

    // ---- Checks ----

    pub fn checks(&self) -> Checks {
        lock(&self.api.checks).clone()
    }

    /// Looks at every registered repository again, unless that was done in the last minute.
    pub async fn refresh(&self, app: &SharedApp) -> Result<()> {
        let _one = self.api.checking.lock().await;
        if self.checks().at.is_some_and(|at| util::now() - at < CHECK_EVERY_S) {
            return Ok(());
        }
        let mut checks = Checks { at: Some(util::now()), ..Checks::default() };
        match self.credential(app).0 {
            Some(credential @ Credential::App { .. }) => self.look(app, &credential, &mut checks).await?,
            Some(credential) => {
                let found = self.account_id(app, &credential).await;
                checks.problem = found.err().map(|e| e.message);
            }
            None => {}
        }
        *lock(&self.api.checks) = checks;
        Ok(())
    }

    async fn look(&self, app: &SharedApp, credential: &Credential, checks: &mut Checks) -> Result<()> {
        let repos: Vec<String> = self.settings.registered(app)?.into_iter().map(|p| p.repo).collect();
        let configured = self.settings.installation_id(app).is_some();
        let lookups = if repos.is_empty() && configured { vec![None] } else { repos.into_iter().map(Some).collect() };
        for repo in lookups {
            match self.installation(app, credential, repo.as_deref()).await {
                Ok(found) => {
                    let id = config::id(&found["id"]).map(|id| id.to_string()).unwrap_or_default();
                    let url = found["html_url"].as_str().filter(|u| u.starts_with("https://github.com/"));
                    let row = checks.installations.entry(id).or_insert_with(|| {
                        json!({
                            "account": found["account"]["login"], "permissions": found["permissions"],
                            "repositories": [], "permissions_url": url,
                        })
                    });
                    if let (Some(list), Some(repo)) = (row["repositories"].as_array_mut(), repo) {
                        list.push(repo.into());
                    }
                }
                Err(e) if e.status == 403 => match repo {
                    Some(repo) => drop(checks.missing.insert(repo, e.message)),
                    None => checks.problem = Some(e.message),
                },
                // Without an answer for one there is none for the others either.
                Err(e) => {
                    checks.problem = Some(e.message);
                    break;
                }
            }
        }
        if !checks.installations.is_empty() && checks.problem.is_none() {
            self.accept_credential(app)?;
        }
        Ok(())
    }

    // ---- Writing ----

    /// Prepares writes to one repository. Events of that repository wait until the result is dropped, so what is
    /// written is known before its webhook is looked at.
    pub async fn writer<'a>(
        &'a self,
        app: &'a SharedApp,
        repo: &'a str,
        permissions: &[&'static str],
    ) -> Result<Writer<'a>> {
        let gate = self.gate(repo).lock_owned().await;
        let (credential, problem) = self.credential(app);
        let credential = credential.ok_or_else(|| {
            let why = problem.unwrap_or("No GitHub credential is saved.");
            Error::conflict(format!("{why} The owner can add one with connect(what=\"github\")."))
        })?;
        let token = self.token(app, &credential, repo, permissions).await?;
        let account = match self.account_id(app, &credential).await {
            Err(e) if self.credential_problem(app).is_some() => return Err(e),
            found => found.ok().flatten(),
        };
        Ok(Writer { hub: self, app, repo, credential, token, account, _gate: gate })
    }
}

pub struct Writer<'a> {
    hub: &'a Hub,
    app: &'a SharedApp,
    repo: &'a str,
    credential: Credential,
    token: String,
    /// Account whose label and close events are ours; none for an App, whose events come from a bot.
    pub account: Option<i64>,
    _gate: tokio::sync::OwnedMutexGuard<()>,
}

impl Writer<'_> {
    /// Sends one change below `/repos/<repo>/`.
    pub async fn send(&self, method: Method, path: &str, body: &Value) -> Result<Value> {
        let path = repo_path(self.repo, path);
        let res = self.hub.request(self.app, (method, &path), &self.token, Some(body)).await?;
        if res.status() == StatusCode::UNAUTHORIZED {
            lock(&self.hub.api.tokens).remove(self.repo);
            self.hub.reject(self.app, &self.credential)?;
        }
        if !res.status().is_success() {
            return Err(refusal(res.status(), self.repo));
        }
        self.hub.accept_credential(self.app)?;
        // The change is made; an answer that cannot be read must not look like a failure.
        Ok(res.json().await.unwrap_or_default())
    }

    /// Marks a change so that its webhook is not taken for news.
    pub fn expect(&self, echo: ledger::Echo) -> Result<()> {
        ledger::expect(self.app, self.repo, echo)
    }
}
