//! `init`, `up`, `serve`, tunnels and logging.

use super::Dir;
use crate::{
    Error, Result,
    app::SharedApp,
    config::{self, Address, Config, Options, address, env},
};
use std::{io::ErrorKind, net::TcpListener, path::PathBuf};

mod instance;
pub mod logging;
mod run;
mod runta;
mod tunnel;

const DEFAULT_PORT: u16 = 8870;

pub async fn init(dir: Dir, public_url: Option<String>, force: bool) -> Result<i32> {
    let root = root_of(&dir)?;
    let public_url = public_url.map(|u| address::normalise("--public-url", &u)).transpose()?;
    let env = env::gather(&env::process(), None)?;
    let port = Config::from_value(serde_json::json!({}), env).port()?;
    let files = instance::Files::new(&root);
    if !force && let Some(path) = files.existing() {
        return Err(Error::conflict(format!("{} already exists; use --force to replace it.", path.display())));
    }
    files.create(public_url.as_deref(), port)?;
    let at = dir.option();
    println!("Configuration: {}", files.config.display());
    println!("Owner key: CRABWIRE_KEY_OWNER in {}", files.env.display());
    println!("Next: crabwire up{at}");
    Ok(0)
}

pub async fn up(dir: Dir, host: Option<String>, public_url: Option<String>, tunnel: Option<String>) -> Result<i32> {
    if tunnel.as_deref() == Some("runta") {
        runta::check(dir.dir.is_some(), host.is_some(), public_url.is_some())?;
        return runta::up("sh").await;
    }
    let mut stop = run::Signals::new()?;
    let root = root_of(&dir)?;
    // Start-up logs wait until the sign-in link is on the screen.
    let logs = logging::hold();
    logging::init(env::get(&env::gather(&env::process(), Some(&root))?, "LOG_LEVEL"));
    let public_url = public_url.map(|u| address::normalise("--public-url", &u)).transpose()?;
    let address = match (&tunnel, &public_url) {
        (Some(_), Some(_)) => return Err(config::error("Use either --tunnel or --public-url.")),
        (Some(_), None) => Address::Pending,
        (None, Some(url)) => Address::Fixed(url.clone()),
        (None, None) => Address::Configured,
    };
    let mut options = Options { dir: dir.dir.clone(), no_env_file: false, address };

    let before = Config::load_with(&options)?;
    let first_run = before.file.is_none() && !before.data_dir().join(config::DATABASE).exists();
    let port = before.port()?;
    let host = host.unwrap_or_else(|| before.host());
    if !address::is_loopback(&host) && tunnel.is_none() && before.public_url().is_none() {
        return Err(config::error(format!(
            "Listening on {host} needs a public address. Use --public-url or --tunnel."
        )));
    }
    let listener = bind(&host, port)?;
    let mut child = None;
    if let Some(kind) = &tunnel {
        let started = tokio::select! {
            biased;
            () = stop.wait() => return Ok(0),
            started = tunnel::start(kind, port) => started?,
        };
        if kind == "cloudflare" {
            println!("This address is temporary. Cloudflare gives a new one each time the tunnel starts.");
        }
        options.address = Address::Fixed(started.url.clone());
        child = Some(started);
    }
    if first_run {
        instance::Files::new(&root).complete(public_url.as_deref(), port, before.env("CRABWIRE_KEY_OWNER"))?;
    }

    let configure = move || {
        let mut cfg = ready_config(&options, &host, port)?;
        if tunnel.is_some() {
            cfg.trust_tunnel();
        }
        Ok(cfg)
    };
    let mut logs = Some(logs);
    let started = move |app: &SharedApp| {
        let base = app.cfg.public_url().unwrap_or_default();
        println!("MCP URL: {base}/mcp");
        if first_run {
            match crate::http::login::create_link(app) {
                Ok((url, _)) => println!("Sign in: {url}"),
                Err(e) => tracing::warn!("no sign-in link: {}", e.message),
            }
        }
        logs.take();
    };
    let result = run::run(listener, configure, started, ended(stop.wait(), tunnel::ended(&mut child))).await;
    tunnel::stop(child).await;
    result.map(|()| 0)
}

/// Ctrl-C reaches the tunnel program as well, so a signal goes before the end of the tunnel.
async fn ended(stop: impl Future<Output = ()>, tunnel: impl Future<Output = Error>) -> Result<()> {
    tokio::select! {
        biased;
        () = stop => Ok(()),
        e = tunnel => Err(e),
    }
}

pub async fn serve(dir: Dir, host: Option<String>) -> Result<i32> {
    let mut stop = run::Signals::new()?;
    let options = Options { no_env_file: dir.dir.is_none(), dir: dir.dir.clone(), address: Address::Configured };
    let env_dir = dir.dir.as_ref().map(|_| root_of(&dir)).transpose()?;
    logging::init(env::get(&env::gather(&env::process(), env_dir.as_deref())?, "LOG_LEVEL"));
    let before = Config::load_with(&options)?;
    let port = before.port_from(&["PORT"], 8000)?;
    let host = host.unwrap_or_else(|| before.host());
    let listener = bind(&host, port)?;
    let bound = host.clone();
    let configure = move || ready_config(&options, &host, port);
    let started = move |app: &SharedApp| {
        let base = app.cfg.public_url();
        tracing::info!("listening on {bound}:{port}, public address {}", base.as_deref().unwrap_or("not set"));
    };
    let ended = async {
        stop.wait().await;
        Ok(())
    };
    run::run(listener, configure, started, ended).await.map(|()| 0)
}

/// The configuration a server runs with: local address and hosted owner key filled in.
fn ready_config(options: &Options, host: &str, port: u16) -> Result<Config> {
    let mut cfg = Config::load_with(options)?;
    if cfg.public_url().is_none() && address::is_loopback(host) {
        cfg.use_local_address(host, port);
    }
    if cfg.env("CRABWIRE_DEPLOY_PLATFORM").is_some() && cfg.env("CRABWIRE_KEY_OWNER").is_none() {
        let key = instance::hosted_owner_key(&cfg.data_dir())?;
        cfg.env.insert("CRABWIRE_KEY_OWNER".into(), key);
    }
    Ok(cfg)
}

fn root_of(dir: &Dir) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    Ok(dir.dir.as_ref().map_or(cwd.clone(), |d| cwd.join(d)))
}

fn bind(host: &str, port: u16) -> Result<TcpListener> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let listener = TcpListener::bind((host, port)).map_err(|e| match e.kind() {
        ErrorKind::AddrInUse => {
            Error::conflict(format!("Port {port} is in use. Choose another one, such as PORT={}.", port ^ 1))
        }
        ErrorKind::PermissionDenied => {
            Error::conflict(format!("Port {port} needs administrator rights. Choose another PORT."))
        }
        _ => Error::conflict(format!("Cannot listen on {host}, port {port}: {e}.")),
    })?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn a_signal_is_no_failure_of_the_tunnel() {
        for _ in 0..50 {
            ended(ready(()), ready(Error::upstream("cloudflared ended"))).await.unwrap();
        }
        assert!(ended(std::future::pending(), ready(Error::upstream("cloudflared ended"))).await.is_err());
    }
}
