//! Credentials of the providers and what happens when one is refused: one notice for each value, with a link that
//! replaces it, until a request succeeds again.

use super::http::Fail;
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        audit,
        claims::{self, Field, Kind, Then},
        notices,
    },
    util,
};
use serde_json::{Value, json};

const REJECTED: &str = "cloud_rejected";

pub(super) struct Key {
    pub env: String,
    pub value: String,
}

/// One line that can be sent in a header.
fn usable(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(super) fn load(app: &SharedApp, env: &str) -> Option<Key> {
    let value = claims::secret(app, env)?.trim().to_string();
    usable(&value).then(|| Key { env: env.into(), value })
}

/// Refuses values that no request could carry, before they are stored.
pub(super) fn check(values: &Value) -> Result<()> {
    let ok = |v: &Value| v.as_str().is_some_and(|v| usable(v.trim()));
    match values.as_object().is_none_or(|m| m.values().all(ok)) {
        true => Ok(()),
        false => Err(Error::invalid("The credential must be one line without spaces.")),
    }
}

fn mark(cfg: &BlockCfg, env: &str) -> String {
    format!("{}:{env}", cfg.name)
}
fn notice(cfg: &BlockCfg, env: &str) -> String {
    format!("{}:credential:{env}", cfg.name)
}

impl Key {
    pub fn version(&self) -> String {
        util::sha256_hex(&self.value)[..24].to_string()
    }

    /// Notes what a request says about this credential. Other failures say nothing.
    pub fn note<T>(&self, app: &SharedApp, cfg: &BlockCfg, title: &str, done: &Result<T, Fail>) {
        self.note_with(app, cfg, title, done, || {
            let label = format!("{title} API key");
            let field = Field { name: self.env.clone(), label: label.clone(), kind: Kind::Token };
            let then = Then { owner: cfg.name.clone(), data: json!({"replaces": self.env}) };
            Ok(claims::create_replacement_link(app, &format!("Replace the {label}"), vec![field], then)?.0)
        });
    }

    /// The same, for a credential that is replaced through a page of its own.
    pub fn note_with<T>(
        &self,
        app: &SharedApp,
        cfg: &BlockCfg,
        title: &str,
        done: &Result<T, Fail>,
        link: impl FnOnce() -> Result<String>,
    ) {
        let noted = match done {
            Ok(_) => clear(app, cfg, &self.env),
            Err(e) if e.is_rejection() => self.reject(app, cfg, title, link),
            Err(_) => Ok(()),
        };
        if let Err(e) = noted {
            tracing::warn!(env = self.env, "state of a credential not saved: {e}");
        }
    }

    pub fn is_rejected(&self, app: &SharedApp, cfg: &BlockCfg) -> bool {
        app.store.kv_get(REJECTED, &mark(cfg, &self.env)).is_ok_and(|v| v == Some(self.version()))
    }

    fn reject(
        &self,
        app: &SharedApp,
        cfg: &BlockCfg,
        title: &str,
        link: impl FnOnce() -> Result<String>,
    ) -> Result<()> {
        if self.is_rejected(app, cfg) {
            return Ok(());
        }
        app.store.kv_set(REJECTED, &mark(cfg, &self.env), &self.version())?;
        audit::record(
            app,
            audit::Entry {
                origin: cfg.name.clone(),
                source: cfg.name.clone(),
                destination: cfg.name.clone(),
                action: "credential_rejected".into(),
                target: self.env.clone(),
                outcome: "failed".into(),
                ..Default::default()
            },
        );
        let next = match link() {
            Ok(link) => format!("Enter a new one here: {link}"),
            Err(e) => {
                tracing::debug!("no link for a refused credential: {e}");
                format!("Set a new value for {}.", self.env)
            }
        };
        let text = format!("{title} refused the saved credential. {next}");
        notices::raise(app, &notice(cfg, &self.env), &text, json!({"name": self.env}));
        Ok(())
    }
}

/// Forgets that a credential was refused.
pub(super) fn clear(app: &SharedApp, cfg: &BlockCfg, env: &str) -> Result<()> {
    if app.store.kv_delete(REJECTED, &mark(cfg, env))? {
        notices::clear(app, &notice(cfg, env));
    }
    Ok(())
}

/// The status line for a missing or refused credential.
pub(super) fn problem(app: &SharedApp, cfg: &BlockCfg, env: &str) -> Option<String> {
    match load(app, env) {
        None => Some(format!("{env} is missing")),
        Some(key) if key.is_rejected(app, cfg) => Some(format!("{env} was refused by the provider")),
        Some(_) => None,
    }
}
