//! Bot tokens: where they come from, and what is remembered about a refused one.

use crate::{Result, app::SharedApp, config::BlockCfg, core::claims, util};
use std::fmt;

const REJECTED: &str = "chat_token_rejected";
const LINK: &str = "chat_token_link";

/// A bot token. Its `Debug` form does not show the value.
#[derive(Clone, PartialEq)]
pub struct BotToken {
    pub value: String,
    /// `env` or `stored`, for `setup.token_source`.
    pub source: &'static str,
}

impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BotToken({})", self.source)
    }
}

/// Variable that holds a block's token: `token_env`, else `<BLOCK>_BOT_TOKEN`.
pub fn token_env(cfg: &BlockCfg) -> String {
    let default = || format!("{}_BOT_TOKEN", cfg.name.to_uppercase().replace('-', "_"));
    cfg.str("token_env").map_or_else(default, str::to_string)
}

pub(super) fn has_access_sign_in(app: &SharedApp) -> bool {
    app.cfg.str("auth.cloudflare_access.team_domain").is_some()
        || app.cfg.env("CLOUDFLARE_ACCESS_TEAM_DOMAIN").is_some()
}

/// The token to use now. A value the owner saved replaces the environment's, except behind Cloudflare Access, where
/// the environment comes first. `source` is `env` whenever the variable is set.
pub fn bot_token(app: &SharedApp, cfg: &BlockCfg) -> Option<BotToken> {
    let name = token_env(cfg);
    let env = app.cfg.env(&name).map(|v| v.trim().to_string());
    let source = if env.is_some() { "env" } else { "stored" };
    let stored = || claims::is_stored(app, &name).then(|| claims::secret(app, &name)).flatten();
    let value = if has_access_sign_in(app) { env.or_else(stored) } else { stored().or(env) }?;
    Some(BotToken { value: value.trim().to_string(), source })
}

/// Remembers that the provider refused `token`. False when another token is in use by now: the refusal is old news.
pub fn reject_token(app: &SharedApp, cfg: &BlockCfg, token: &str) -> Result<bool> {
    let current = bot_token(app, cfg).is_some_and(|t| util::ct_eq(t.value, token));
    if current {
        app.store.kv_set(REJECTED, &cfg.name, &util::sha256_hex(token))?;
    }
    Ok(current)
}

/// Forgets a refusal after the provider took the token.
pub fn token_accepted(app: &SharedApp, cfg: &BlockCfg) -> Result<()> {
    app.store.kv_delete(REJECTED, &cfg.name)?;
    app.store.kv_delete(LINK, &cfg.name)?;
    Ok(())
}

/// True while the token in use is one the provider refused.
pub fn token_is_rejected(app: &SharedApp, cfg: &BlockCfg) -> Result<bool> {
    let Some(refused) = app.store.kv_get(REJECTED, &cfg.name)? else { return Ok(false) };
    Ok(bot_token(app, cfg).is_some_and(|t| util::ct_eq(util::sha256_hex(t.value), refused)))
}

fn fingerprint(app: &SharedApp, cfg: &BlockCfg) -> String {
    bot_token(app, cfg).map(|t| util::sha256_hex(t.value)).unwrap_or_default()
}

pub(super) fn note_link(app: &SharedApp, cfg: &BlockCfg, expires_at: f64) -> Result<()> {
    app.store.kv_set(LINK, &cfg.name, &format!("{expires_at} {}", fingerprint(app, cfg)))
}

/// True while a link is open and the token it was made to replace is still the one in use.
pub(super) fn link_is_pending(app: &SharedApp, cfg: &BlockCfg) -> Result<bool> {
    let Some(link) = app.store.kv_get(LINK, &cfg.name)? else { return Ok(false) };
    let (expires, before) = link.split_once(' ').unwrap_or((&link, ""));
    Ok(expires.parse::<f64>().is_ok_and(|t| t > util::now()) && before == fingerprint(app, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    #[test]
    fn a_refusal_belongs_to_one_token() {
        let mut config = test_config(json!({"blocks": {"tele-two": {"use": "webhook"}}}));
        config.env.insert("TELE_TWO_BOT_TOKEN".into(), "first-token".into());
        let app = App::for_tests(config);
        let cfg = super::super::block_cfg(&app, "tele-two").unwrap();
        assert_eq!(bot_token(&app, &cfg).unwrap(), BotToken { value: "first-token".into(), source: "env" });
        assert!(!format!("{:?}", bot_token(&app, &cfg)).contains("first"));

        assert!(!reject_token(&app, &cfg, "older-token").unwrap());
        assert!(!token_is_rejected(&app, &cfg).unwrap());
        assert!(reject_token(&app, &cfg, "first-token").unwrap());
        assert!(token_is_rejected(&app, &cfg).unwrap());
        assert!(!app.store.kv_get(REJECTED, "tele-two").unwrap().unwrap().contains("first"));
        token_accepted(&app, &cfg).unwrap();
        assert!(!token_is_rejected(&app, &cfg).unwrap());
    }

    #[test]
    fn a_link_is_pending_until_it_expires() {
        let app = App::for_tests(test_config(json!({"blocks": {"t": {"use": "webhook"}}})));
        let cfg = super::super::block_cfg(&app, "t").unwrap();
        note_link(&app, &cfg, util::now() + 5.0).unwrap();
        assert!(link_is_pending(&app, &cfg).unwrap());
        note_link(&app, &cfg, util::now() - 5.0).unwrap();
        assert!(!link_is_pending(&app, &cfg).unwrap());
    }
}
